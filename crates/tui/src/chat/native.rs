//! Resolve account-bound chat on the same daemon connection used to send the turn.
use super::{Order, ThreadAccount};
use poimen_protocol::v2::{
    native::{ChatFeature, NativeAccount},
    threads::ThreadInfo,
};
use poimen_sdk::{
    ControlClient, ControlError,
    control::{Operation, Reply, Uuid},
};
use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf, time::Instant};

/// Resolve from the thread's own directory. A role may come from the project;
/// an ordinary native chat uses the user's adapter default.
fn requested_model(info: &ThreadInfo, backend: &str) -> Result<Option<String>, ControlError> {
    let root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|_| reject("invalid_config"))?;
    let cwd = info.cwd.bytes().ok_or(ControlError::InvalidReply)?;
    let project = info
        .role
        .as_ref()
        .map(|_| PathBuf::from(OsString::from_vec(cwd)).join(".poimen/config.toml"));
    let config = poimen_config::load(&root, project.as_deref(), poimen_local::current_uid())
        .map_err(|_| reject("invalid_config"))?
        .config;
    let role = info
        .role
        .as_ref()
        .map(|id| config.roles.get(id).ok_or_else(|| reject("unknown_role")))
        .transpose()?;
    let vendor = config
        .vendors
        .get(backend)
        .filter(|v| !v.disabled)
        .ok_or_else(|| reject("unknown_vendor"))?;
    Ok(role
        .and_then(|r| r.model.clone())
        .or_else(|| vendor.default_model.clone()))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Binding {
    pub account: NativeAccount,
    pub workspace: String,
}

fn reject(code: &str) -> ControlError {
    ControlError::Rejected {
        code: code.into(),
        message: code.into(),
    }
}

pub(super) fn account(
    client: &mut ControlClient,
    owner: &ThreadAccount,
    end: Instant,
) -> Result<NativeAccount, ControlError> {
    let mut rows = client.native_accounts_until(Some(owner.id.clone()), end)?;
    match rows.pop() {
        Some(row) if rows.is_empty() && row.id == owner.id && row.provider == owner.provider => {
            Ok(row)
        }
        _ => Err(reject("ambiguous_or_unavailable_account")),
    }
}

impl Binding {
    fn verify(
        &self,
        client: &mut ControlClient,
        thread: Uuid,
        end: Instant,
    ) -> Result<(), ControlError> {
        let Reply::Thread { thread: info } =
            client.call_until(Operation::ThreadGet { thread }, end)?
        else {
            return Err(ControlError::InvalidReply);
        };
        let owner = info
            .account
            .as_ref()
            .filter(|a| {
                a.id == self.account.id
                    && a.provider == self.account.provider
                    && info.thread == thread
                    && info.workspace == self.workspace
            })
            .ok_or_else(|| reject("thread_owner_changed"))?;
        let current = account(client, owner, end)?;
        if current.billing != self.account.billing || current.backend != self.account.backend {
            return Err(reject("account_binding_changed"));
        }
        let backend = current
            .backend
            .as_ref()
            .ok_or_else(|| reject("native_chat_unavailable"))?;
        if !current.installed
            || !current.features.contains(&ChatFeature::Streaming)
            || !current.features.contains(&ChatFeature::ModelCatalog)
        {
            return Err(reject("native_chat_unavailable"));
        }
        if info.vendor.as_ref().is_some_and(|v| v != backend) {
            return Err(reject("thread_transport_mismatch"));
        }
        let requested = requested_model(&info, backend)?;
        let models = client.native_models_until(current.id, end)?;
        if models.is_empty()
            || requested
                .as_ref()
                .is_some_and(|model| !models.contains(model))
        {
            return Err(reject("model_unavailable"));
        }
        Ok(())
    }
}

pub(super) fn verify(
    client: &mut ControlClient,
    order: &Order,
    end: Instant,
) -> Result<(), ControlError> {
    match order {
        Order::Create {
            account: Some(owner),
            ..
        } => {
            let row = account(client, owner, end)?;
            if row.backend.is_none()
                || !row.installed
                || !row.features.contains(&ChatFeature::Streaming)
            {
                return Err(reject("native_chat_unavailable"));
            }
            Ok(())
        }
        Order::Send {
            thread,
            binding: Some(binding),
            ..
        }
        | Order::Steer {
            thread,
            binding: Some(binding),
            ..
        } => binding.verify(client, *thread, end),
        _ => Ok(()),
    }
}
