//! Built-in host tools: job control, skills, targets and scripts, beside the target tools.

pub(crate) mod jobs;
mod script;
mod skills;

pub(crate) mod targets;

use crate::tool::catalog::RegistryError;
use crate::{job::JobManager, session::SessionStore, tool::ToolRegistryBuilder};

pub(crate) use script::install_script_tool;
pub use skills::{
    Held, HostSkills, INSTRUCTIONS_FILE, InvalidSkillInstructions, KeptSkill, Shown,
    SkillInstructions, SkillWarning, Stamp, held, unlisted,
};

/// Register the standard workspace, process, and job-control tool set.
pub(crate) fn register_coding_tools(
    builder: &mut ToolRegistryBuilder,
    store: SessionStore,
    jobs: JobManager,
    skills: HostSkills,
    router: crate::target::TargetRouter,
    root_os: skyhook_base::host::Os,
) -> Result<(), RegistryError> {
    crate::tool::target_tools::register(builder)?;
    jobs::register(builder, jobs)?;
    skills::register(builder, skills, store, router.root_machine().clone())?;
    targets::register(builder, router, root_os)?;
    Ok(())
}
