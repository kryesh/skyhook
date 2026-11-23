//! Built-in host tools: job control, skills, targets and scripts, beside the target tools.

pub(crate) mod jobs;
mod script;
mod skills;

mod targets;

use crate::tool::catalog::RegistryError;
use crate::{job::JobManager, session::SessionStore, tool::ToolRegistryBuilder};

pub(crate) use script::install_script_tool;
pub use skills::{
    Held, HostSkills, INSTRUCTIONS_FILE, InvalidSkillInstructions, InvalidSkillName, KeptSkill,
    Shown, SkillInstructions, SkillName, SkillWarning, held, names_within,
};

/// Register the standard workspace, process, and job-control tool set.
pub(crate) fn register_coding_tools(
    builder: &mut ToolRegistryBuilder,
    store: SessionStore,
    jobs: JobManager,
    skills: HostSkills,
    router: crate::target::TargetRouter,
) -> Result<(), RegistryError> {
    crate::tool::target_tools::register(builder)?;
    jobs::register(builder, jobs)?;
    skills::register(builder, skills, store, router.root_machine().clone())?;
    targets::register(builder, router)?;
    Ok(())
}
