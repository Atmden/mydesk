//! Messages between the GUI and the service agent over the `mydesk_agent` named pipe.

use serde::{Deserialize, Serialize};

#[cfg_attr(not(windows), allow(dead_code))]
pub const AGENT_PIPE: &str = r"\\.\pipe\mydesk_agent";

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum GuiToAgent {
    RefreshPassword,
    Approval { req: u64, accept: bool },
    DisconnectAll,
    ReloadConfig,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct AgentStatus {
    pub id: Option<String>,
    pub online: bool,
    pub server_status: String,
    pub one_time_password: String,
    pub active_sessions: u32,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum AgentToGui {
    Status(AgentStatus),
    ApprovalRequest {
        req: u64,
        peer_id: String,
        peer_name: String,
    },
}
