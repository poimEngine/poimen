//! Public local account metadata. Profile paths and provider identities stay on the host.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    Subscription,
    ApiKey,
    Cloud,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChatFeature {
    DeviceLogin,
    ModelCatalog,
    Streaming,
    Tools,
    Approval,
    Cancel,
    Resume,
    Usage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NativeAccount {
    pub id: String,
    pub alias: String,
    pub provider: String,
    pub billing: Billing,
    pub backend: Option<String>,
    pub installed: bool,
    /// Supported by the local integration. The backend negotiates optional features per session.
    pub features: Vec<ChatFeature>,
}
