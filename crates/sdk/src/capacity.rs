//! Workspace-scoped daemon decisions. Manual quota hints are not part of this API.
use crate::{PoimenClient, SdkError, WorkspaceId};
pub use poimen_protocol::capacity::*;
use poimen_protocol::{RequestBody, ResponseBody};

impl PoimenClient {
    pub fn capacity_task(
        &mut self,
        workspace: WorkspaceId,
        action: TaskAction,
    ) -> Result<CapacityTask, SdkError> {
        match self.call(RequestBody::CapacityTask {
            workspace,
            action: Box::new(action),
        })? {
            ResponseBody::CapacityTask { task } if task.workspace == workspace.to_string() => {
                Ok(*task)
            }
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            _ => Err(SdkError::UnexpectedResponse(
                "expected workspace capacity decision".into(),
            )),
        }
    }
}
