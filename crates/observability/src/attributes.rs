//! The ONE place that names Langfuse OTel attributes (doc 06 §3.2), verified in
//! `docs/spikes/langfuse.md` against Langfuse 4.88.

pub const OBS_TYPE: &str = "langfuse.observation.type";
pub const OBS_INPUT: &str = "langfuse.observation.input";
pub const OBS_OUTPUT: &str = "langfuse.observation.output";
pub const OBS_LEVEL: &str = "langfuse.observation.level";
pub const OBS_STATUS: &str = "langfuse.observation.status_message";
pub const OBS_MODEL: &str = "langfuse.observation.model.name";
pub const OBS_MODEL_PARAMS: &str = "langfuse.observation.model.parameters";
pub const OBS_USAGE: &str = "langfuse.observation.usage_details";
pub const OBS_COST: &str = "langfuse.observation.cost_details";
pub const OBS_METADATA_PREFIX: &str = "langfuse.observation.metadata.";

pub const TRACE_NAME: &str = "langfuse.trace.name";
pub const TRACE_TAGS: &str = "langfuse.trace.tags";
pub const TRACE_METADATA_PREFIX: &str = "langfuse.trace.metadata.";
pub const USER_ID: &str = "langfuse.user.id";
pub const SESSION_ID: &str = "langfuse.session.id";
pub const RELEASE: &str = "langfuse.release";
pub const VERSION: &str = "langfuse.version";
pub const ENVIRONMENT: &str = "langfuse.environment";

pub const TYPE_AGENT: &str = "agent";
pub const TYPE_GENERATION: &str = "generation";
pub const TYPE_TOOL: &str = "tool";
pub const TYPE_EVENT: &str = "event";

pub const LEVEL_ERROR: &str = "ERROR";
pub const LEVEL_DEFAULT: &str = "DEFAULT";
