//! 编排层：干活的地方。
//!
//! 全部通过 [`crate::bus::EventBus`] 说话，不直接碰 store、不碰渲染。

pub mod cancel;
pub mod capabilities;
pub mod capture;
pub mod deliverable;
pub mod devprogress;
pub mod intent;
pub mod kb;
pub(crate) mod intent_evidence;
pub mod hooks;
pub mod lessons;
pub mod ledger;
pub mod llm;
pub mod llm_intent;
pub mod llm_planner;
pub mod llm_review;
pub mod mcp;
pub mod memory;
pub mod memory_import;
pub mod memory_patch;
pub mod notes;
pub mod orchestrator;
pub mod patterns;
pub mod persona;
pub mod plan;
pub mod planner;
pub mod plugins;
pub mod recon;
pub mod reflect;
pub mod review;
pub mod skills;
pub mod sleep;
pub mod speech;
pub mod team;
pub mod tidy;
pub mod tool_review;
pub mod vault;

pub use deliverable::{
    render_markdown, DeliverableDoc, DeliverableSaved, DeliverableSection, DeliverableSink,
    DeliverableStats, NoDeliverables,
};
pub use intent::{IntentInput, IntentReviewer, IntentTaskBrief, IntentVerdict};
pub use llm::{ChatBackend, ChatOut, ChatRequest, LlmClient, LlmConfig, LlmError};
pub use llm_intent::LlmIntentReviewer;
pub use llm_planner::{AgentBrief, LlmPlanner};
pub use llm_review::LlmSoftReviewer;
pub use memory::{FactCell, FactKind, MemoryDraft};
pub use orchestrator::{Orchestrator, OrchestratorError, RunReport, TaskSummary};
pub use persona::{distill, MemoryItem, Persona, PersonaCell};
pub use planner::{PlanDraft, PlanError, Planner, TaskDraft};
pub use recon::{
    render as render_recon, NoRecon, ReconFile, ReconRequest, ReconSnapshot, ReconSource,
};
pub use review::{
    evaluate_hard_rule, run_hard_checks, HardCheckResult, MockSoftReviewer, SoftReviewInput,
    SoftReviewOutput, SoftReviewer,
};
