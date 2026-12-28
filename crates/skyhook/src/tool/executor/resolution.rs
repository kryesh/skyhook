//! Where a call's paths resolve, and what the call then needs approved: those on a
//! root in this process resolve as the call is planned, the rest once its connections
//! open.

use super::planning::Located;
use super::*;
use crate::job::output::{HeldFile, Reach as FileReach};
use crate::remote::{Landed, PreparedConnection};
use crate::target::Reach;
use crate::tool::admission::{
    PathPreflight, admit_paths, assemble_permissions, preflight, scope_capabilities,
};
use skyhook_base::failure::{Effects, PathFact};
use skyhook_base::path::TargetPath;
use skyhook_config::target::Revisions;
use skyhook_tools::{
    diagnostic::RequestEffects,
    error::AdmissionError,
    path::{JobWorkspace, PathAccess, PathArgument},
    source::{Offered, Source},
};
use skyhook_worker::op::{self, PathKind};

pub(super) enum CallSite {
    /// In this process, on no machine: a host tool's call, whose input names none.
    Host,
    /// On the root, in this process, which resolved them as the call was planned.
    Here(ExecutionTarget, PathPreflight),
    /// Where the connection at its index reaches.
    Connection(usize),
}

/// A connection a call opens: how it reaches its machine, and the workspace it runs
/// in there, the machine joining these segments.
pub(super) struct PlannedConnection {
    pub(super) reach: Reach,
    pub(super) workspace: Vec<TargetPath>,
}

/// When a call's paths resolve, and so how it is approved.
pub(super) enum Admission {
    /// All in this process, as the call was planned: it is approved once.
    Resolved(Resolution),
    /// Some where its connections reach: their routes are approved before any
    /// opens, and the rest of the call once they resolved its paths.
    Routed {
        connections: Vec<PlannedConnection>,
        pending: Pending,
    },
}

pub(super) struct Pending {
    pub(super) call: CallSite,
    pub(super) source: Option<PlannedSource>,
    pub(super) job: Option<PlacedJob>,
    pub(super) derived: Vec<PermissionUse>,
}

/// A source argument's read, where the source is.
pub(super) enum PlannedSource {
    /// On the root, resolved as the call was planned.
    Here(PendingSource, PathPreflight),
    /// Where the connection at its index reaches, resolved once it opens.
    Connection(PendingSource<usize>),
}

pub(super) enum PlacedJob {
    /// On the root, its workspace resolved as the call was planned.
    Here(ResolvedJob, PathPreflight),
    /// On the target a connection reaches, in the workspace it resolved as it opened.
    Connection(usize),
    /// On the root a connection reaches, in this workspace, asked for from the one the
    /// connection opened in: the root resolves it as a path of the call, which makes a
    /// missing one, as on a root in this process.
    Root(usize, TargetPath),
}

/// A call's paths as the machines holding them resolved them, and what it needs
/// approved.
pub(super) struct Resolution {
    /// The machine the call runs on: none for a host tool's.
    pub(super) target: Option<ExecutionTarget>,
    pub(super) job: Option<ResolvedJob>,
    pub(super) source: Option<PendingSource>,
    pub(super) permissions: Vec<PermissionUse>,
    pub(super) path_facts: Vec<PathFact>,
    /// How the call fails once authorized, which may not ask anyone, when a
    /// path it names outside the root does not resolve.
    pub(super) unresolved: Option<ToolError>,
    /// Approved before its operation flew in the flight that resolved its paths, as it
    /// performs there; none when it did not fly or is held there.
    pub(super) performing: Option<Preapproved>,
}

/// A routed call approved in advance for every path it names resolving inside its
/// target's authorization root, so its operation starts in the flight that resolves
/// them.
#[derive(Clone, Copy)]
pub(super) struct Preapproved {
    /// Whether it may only read, so stopping its operation leaves nothing changed.
    reads_only: bool,
    /// The job its operation runs as.
    job: JobId,
}

/// How a call fails once stopped, whose operation may be performing when `flight`
/// is some.
pub(super) fn stopped(flight: Option<Preapproved>, error: ToolError) -> ToolError {
    match flight {
        Some(Preapproved {
            reads_only: false, ..
        }) => (error.effects(Effects::Unknown)).request(RequestEffects::MayHaveExecuted),
        Some(Preapproved {
            reads_only: true, ..
        })
        | None => error,
    }
}

pub(super) struct ResolvedJob {
    pub(super) target: ExecutionTarget,
    pub(super) runs_in: ExecutionLocation,
    /// Whether its call creates the workspace it runs in.
    pub(super) creates: JobWorkspace,
}

/// The targets a call's connections reach, in the order it opened them.
pub(super) struct Targets<'a>(pub(super) &'a [PreparedConnection]);

impl Targets<'_> {
    fn connection(&self, index: usize) -> ExecutionTarget {
        ExecutionTarget::Remote(self.0[index].clone())
    }

    /// The workspace connection `index`'s target resolved as it opened.
    fn workspace(&self, index: usize) -> &TargetPath {
        self.0[index].workspace()
    }

    /// Place what `pending` runs or reads over a connection in the workspace its
    /// target resolved, in place of the one its definition spells: paths resolve,
    /// are scoped and are shown against the directory the target runs them in.
    pub(super) fn place(&self, call: &mut PlannedCall, pending: &mut Pending) {
        if let CallSite::Connection(index) = pending.call {
            call.execution_location.workspace = self.workspace(index).clone();
        }
        if let Some(PlannedSource::Connection(source)) = &mut pending.source {
            source.location.workspace = self.workspace(source.target).clone();
        }
    }

    /// The route each of the call's connections was admitted along.
    pub(super) fn admitted(&self) -> Vec<Revisions> {
        (self.0.iter())
            .map(|connection| connection.admitted().clone())
            .collect()
    }
}

impl ToolExecutor {
    /// Approve `call`, connected to `targets`, for `subject` in advance of its paths
    /// resolving inside its target's authorization root: it names some, none needing
    /// a permission of its own there, it reads no source and places no job, and the
    /// request it makes once they do is allowed without asking anyone. That request is
    /// the call's own when they do.
    pub(super) async fn preapprove(
        &self,
        call: &mut PlannedCall,
        pending: &Pending,
        targets: &Targets<'_>,
        subject: &AuthorizationSubject,
    ) -> Option<Preapproved> {
        let (CallSite::Connection(_), None, None) = (&pending.call, &pending.source, &pending.job)
        else {
            return None;
        };
        let paths = call.work.paths();
        if paths.is_empty() || !skyhook_tools::path::workspace_scoped(&paths) {
            return None;
        }
        drop(paths);
        let location = &call.execution_location;
        let scope = (&location.target, &location.workspace);
        let (inside, derived) = (PathPreflight::default(), pending.derived.clone());
        let permissions =
            assemble_permissions(&call.tool, scope, &self.capabilities, derived, &inside).ok()?;
        let reads_only = (permissions.iter()).all(|use_| use_.capability == Capability::Read);
        let (arguments, admitted) = (
            (&*call.tool, &call.authorization_arguments),
            targets.admitted(),
        );
        let approved = self.approve(subject, arguments, permissions, Asking::Never, &admitted);
        approved.await.ok()?;
        let job = subject.job;
        Some(Preapproved { reads_only, job })
    }

    /// Resolve each of `call`'s paths still to resolve on the machine holding it, its
    /// input's in place, then assemble the permissions the call needs: those of its
    /// tool, of its input, and of the paths, which need their own beyond the root. A
    /// call `preapproved` starts its operation in the flight that resolves its own,
    /// with what its process is given where it runs, and is `sent` once that flight is.
    pub(super) async fn resolve(
        &self,
        call: &mut PlannedCall,
        pending: Pending,
        targets: Targets<'_>,
        preapproved: Option<(Preapproved, skyhook_worker::origin::ProcessEnvironment)>,
        sent: &mut Option<Preapproved>,
    ) -> Result<Resolution, ToolError> {
        let Pending {
            call: site,
            source,
            job,
            derived,
        } = pending;
        let (tool, location) = (&call.tool, &call.execution_location);
        let invalid = invalid(tool, location);
        let (target, mut path, performing) = match site {
            CallSite::Host => (None, PathPreflight::default(), None),
            CallSite::Here(here, path) => (Some(here), path, None),
            CallSite::Connection(index) => {
                let target = targets.connection(index);
                let connection = &targets.0[index];
                let landed = match preapproved {
                    None => None,
                    Some((flown, environment)) => {
                        let spills = self.shared.jobs.spills(flown.job);
                        let site = (location.clone(), environment, spills);
                        match call.work.fly(connection, site) {
                            Some(flight) => {
                                // Its first poll sends the operation, before it can yield.
                                *sent = Some(flown);
                                Some(flight.await.map_err(&invalid)?)
                            }
                            None => None,
                        }
                    }
                };
                let (path, performing) = match landed {
                    None => (
                        admit_paths(&target, call.work.paths(), location).await,
                        None,
                    ),
                    Some(Landed::Performing(resolved)) => {
                        (preflight(call.work.paths(), resolved, location), *sent)
                    }
                    Some(Landed::Held(resolved)) => {
                        (preflight(call.work.paths(), resolved, location), None)
                    }
                };
                (Some(target), path.map_err(&invalid)?, performing)
            }
        };
        let (job, placed) = match job {
            None => (None, PathPreflight::default()),
            Some(PlacedJob::Here(job, placed)) => (Some(job), placed),
            Some(PlacedJob::Connection(index)) => {
                let runs_in = ExecutionLocation {
                    target: call.job_location.target.clone(),
                    workspace: targets.workspace(index).clone(),
                };
                let job = ResolvedJob::existing(targets.connection(index), runs_in);
                (Some(job), PathPreflight::default())
            }
            Some(PlacedJob::Root(index, requested)) => {
                let from = ExecutionLocation {
                    target: call.job_location.target.clone(),
                    workspace: targets.workspace(index).clone(),
                };
                let resolving = self.resolve_job(targets.connection(index), from, requested);
                let (_, job, placed) = resolving.await?;
                (Some(job), placed)
            }
        };
        path.permissions.extend(placed.permissions);
        let mut unresolved = (path.unresolved.take().or(placed.unresolved)).map(&invalid);
        // A source's read is the call's own, where the source is: it takes the place of
        // the read the tool is scoped to where it runs.
        let mut derived = derived;
        let source = match source {
            None => None,
            Some(source) => {
                let (source, preflight) = match source {
                    PlannedSource::Here(source, preflight) => (source, preflight),
                    PlannedSource::Connection(PendingSource {
                        target: index,
                        location,
                        path,
                    }) => PendingSource::resolve(targets.connection(index), location, path).await?,
                };
                derived.extend(preflight.permissions);
                unresolved = unresolved.or(preflight.unresolved.map(ToolError::from));
                Some(source)
            }
        };
        let scope = (&location.target, &location.workspace);
        let permissions = assemble_permissions(tool, scope, &self.capabilities, derived, &path)
            .map_err(&invalid)?;
        Ok(Resolution {
            target,
            job,
            source,
            permissions,
            path_facts: path.paths,
            unresolved,
            performing,
        })
    }

    /// Resolve a job's workspace on `root`, the session's root, `requested` from
    /// `location`'s: a missing one inside the authorization root is a write the caller
    /// must hold, which the job's call makes. With it comes the workspace as its
    /// target spelled it, which a job that does not exist yet shows: `..` kept, as
    /// resolving would disclose where a link leads before approval, and collapsing
    /// would claim a location it never means.
    pub(super) async fn resolve_job(
        &self,
        root: ExecutionTarget,
        location: ExecutionLocation,
        mut requested: TargetPath,
    ) -> Result<(TargetPath, ResolvedJob, PathPreflight), ToolError> {
        let paths = [(requested.clone(), PathKind::Workspace)];
        let workspace = location.workspace.clone();
        let [resolved] = crate::target::files::resolved_each(&root, workspace, paths).await?;
        let spelled = resolved.spelled.clone();
        let argument = PathArgument::new(&mut requested, PathAccess::Read, PathKind::Workspace);
        let mut preflight = preflight(vec![argument], vec![resolved], &location)?;
        let creates = preflight.found;
        let runs_in = ExecutionLocation {
            target: location.target,
            workspace: requested,
        };
        if creates == JobWorkspace::Missing {
            if !self.capabilities.contains(&Capability::Write) {
                return Err(refused_workspace(
                    "does not exist, and creating it needs write",
                ));
            }
            // A write to the workspace it creates, as resolved.
            let (target, workspace) = (&runs_in.target, &runs_in.workspace);
            let write = scope_capabilities(vec![Capability::Write], target, workspace, None);
            preflight.permissions.extend(write);
        }
        let job = ResolvedJob {
            target: root,
            runs_in,
            creates,
        };
        Ok((spelled, job, preflight))
    }
}

impl ResolvedJob {
    /// A job that runs `runs_in`, on `target`, a workspace that exists.
    pub(super) fn existing(target: ExecutionTarget, runs_in: ExecutionLocation) -> Self {
        let creates = JobWorkspace::Exists;
        Self {
            target,
            runs_in,
            creates,
        }
    }
}

/// How a call fails to be admitted: a validation of its tool, where the tool runs.
pub(super) fn invalid(
    tool: &crate::tool::RegisteredTool,
    location: &ExecutionLocation,
) -> impl Fn(AdmissionError) -> ToolError + use<> {
    let context = PartialContext::new(Operation::Validate, Subject::Tool(tool.name().to_owned()))
        .at(tool.placement().site(location));
    move |error| ToolError::from(error).or(context.clone())
}

/// A job's workspace refused as its argument names it.
pub(super) fn refused_workspace(reason: &str) -> ToolError {
    ToolError::invalid_arguments(reason)
        .operation(Operation::Validate, Subject::argument(["workspace"]))
        .effects(Effects::NotStarted)
}

/// A source argument's read on `target`, where it lives: until its connection opens,
/// that connection's index. Resolved there, it opens as its call starts.
pub(super) struct PendingSource<T = ExecutionTarget> {
    pub(super) target: T,
    pub(super) path: TargetPath,
    pub(super) location: ExecutionLocation,
}

impl PendingSource {
    /// Resolve source argument `path` on `target`, where `location` reads it, its read
    /// scoped to the workspace there.
    pub(super) async fn resolve(
        target: ExecutionTarget,
        location: ExecutionLocation,
        mut path: TargetPath,
    ) -> Result<(Self, PathPreflight), ToolError> {
        let read = vec![Capability::Read];
        let mut permissions = scope_capabilities(read, &location.target, &location.workspace, None);
        let argument = PathArgument::new(&mut path, PathAccess::Read, PathKind::Existing);
        let mut preflight = admit_paths(&target, vec![argument], &location).await?;
        permissions.append(&mut preflight.permissions);
        preflight.permissions = permissions;
        let source = Self {
            target,
            path,
            location,
        };
        Ok((source, preflight))
    }

    /// The source opened for `context`'s call: one on the machine the call writes to is
    /// read there, and any other is offered by its own machine, whose stream crosses
    /// the host once.
    pub(super) async fn open(self, context: &ToolContext) -> Result<Source, ToolError> {
        use skyhook_tools::error::CallError;
        use skyhook_worker::target::Target as _;
        let Self {
            target,
            path,
            location,
        } = self;
        // A host tool's call writes on no machine, whichever its location names.
        let writes_there =
            context.target().is_ok() && location.target == context.execution_location().target;
        if writes_there {
            return Ok(Source::Here(path));
        }
        let (relay, answers) = crate::remote::stream::pipe();
        let running = target.run(op::Offer { path, answers }).await?;
        let failed = Arc::new(std::sync::OnceLock::new());
        let told = failed.clone();
        let stream = relay.stream(running, move |ended| {
            let failure = match ended {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(failure)) => CallError::from(failure),
                Err(unreached) => CallError::from(unreached),
            };
            let site = FailureSite::Execution(location);
            let _ = told.set(failure.or(PartialContext::default().at(site)));
            // An offer ends with an explicit Done. EOF before it lets the copy report
            // its effects; a read error would cancel a remote copy instead.
            Ok::<_, !>(())
        });
        let skyhook_worker::origin::transport::Transport {
            input: answers,
            output,
            owner,
        } = stream;
        Ok(Source::offered(Offered {
            sent: op::Input::new(output),
            answers,
            failed,
            owner,
        }))
    }
}

/// A call's reach to what a job's target holds of its saved output: the machine is
/// reached as the call's own would be, its route approved before it connects, and
/// only along the route the file was kept on. A stream that target wrote is the
/// session's own saved output, read back as its database is.
pub(super) struct CallReach {
    pub(super) executor: ToolExecutor,
    pub(super) tool: Arc<crate::tool::RegisteredTool>,
    pub(super) arguments: skyhook_tools::arguments::Arguments,
    pub(super) subject: AuthorizationSubject,
}

impl FileReach for CallReach {
    fn reach<'a>(
        &'a self,
        ran: &'a ExecutionLocation,
        file: crate::session::TargetFile,
    ) -> futures_util::future::BoxFuture<'a, Result<HeldFile, ToolError>> {
        Box::pin(self.reached(ran, file))
    }
}

impl CallReach {
    async fn reached(
        &self,
        ran: &ExecutionLocation,
        crate::session::TargetFile { file, route: kept }: crate::session::TargetFile,
    ) -> Result<HeldFile, ToolError> {
        use crate::tool::authorization::AuthorizationArguments;
        let (executor, subject) = (&self.executor, &self.subject);
        let explicit = (ran.target != executor.caller_location.target).then(|| ran.target.clone());
        let planning::SelectedLocation { location, machine } = executor.locate(explicit)?;
        let refused = |error| dispatch::refusal(self.tool.name(), error);
        let reach = match &machine {
            Located::Here(_) => None,
            Located::Connection(reach) => Some(reach),
        };
        // The file is on the machine its run reached. A route since redefined reaches
        // another, whose file at the same path is not the one kept.
        if reach.map_or_else(Vec::new, Reach::identity) != kept {
            return Err(refused(AuthorizationError::TargetRedefined));
        }
        let (target, location) = match machine {
            Located::Here(here) => (here, location),
            Located::Connection(reach) => {
                let arguments = AuthorizationArguments {
                    tool: self.arguments.clone(),
                    route: reach.authorization_arguments(),
                    source: None,
                };
                let request = (&*self.tool, &arguments);
                let routes = reach.permissions();
                let approved = executor.approve(subject, request, routes, Asking::Allowed, &[]);
                approved.await.map_err(refused)?;
                let workspace = vec![location.workspace.clone()];
                let connection = executor
                    .shared
                    .router
                    .prepare(reach, workspace, subject)
                    .await?;
                let workspace = connection.workspace().clone();
                let location = ExecutionLocation {
                    target: location.target,
                    workspace,
                };
                (ExecutionTarget::Remote(connection), location)
            }
        };
        Ok(HeldFile::on(target, location, file))
    }
}
