use super::{Outcome, Session, check, now, user_config};
use crate::server::conversation;
use poimen_config::accounts::{Access, Account, check_profile};
use poimen_protocol::v2::Reply;
use poimen_protocol::v2::native::{Billing, ChatFeature, NativeAccount};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static CATALOG: Mutex<()> = Mutex::new(());

fn metadata(account: &Account, config: &poimen_config::Config) -> NativeAccount {
    let installed = |name: &str| {
        config
            .vendors
            .get(name)
            .is_some_and(|v| !v.disabled && poimen_config::is_command_on_path(&v.command))
    };
    let backend = match (&*account.provider, account.access) {
        ("codex", Access::ApiKey | Access::Subscription) => Some("codex-acp"),
        ("claude", Access::ApiKey | Access::Cloud) if account.profile.is_some() => {
            Some("claude-api-acp")
        }
        _ => None,
    };
    let billing = match account.access {
        Access::Subscription => Billing::Subscription,
        Access::ApiKey => Billing::ApiKey,
        Access::Cloud => Billing::Cloud,
        Access::Unknown => Billing::Unknown,
    };
    let mut features = Vec::new();
    if account.provider == "codex" && account.access == Access::Subscription && installed("codex") {
        features.push(ChatFeature::DeviceLogin);
    }
    if backend.is_some_and(|backend| {
        (backend == "codex-acp" && installed("codex"))
            || (backend == "claude-api-acp" && installed(backend))
    }) {
        features.push(ChatFeature::ModelCatalog);
    }
    let installed = backend.is_some_and(installed);
    if installed {
        features.extend([
            ChatFeature::Streaming,
            ChatFeature::Tools,
            ChatFeature::Approval,
            ChatFeature::Cancel,
            ChatFeature::Resume,
            ChatFeature::Usage,
        ]);
    }
    NativeAccount {
        id: account.id.clone(),
        alias: account.alias.clone(),
        provider: account.provider.clone(),
        billing,
        backend: backend.map(str::to_owned),
        installed,
        features,
    }
}

impl Session<'_> {
    pub(super) fn native_accounts(&self, sel: Option<&str>) -> Outcome<Reply> {
        if self.client {
            return Err("forbidden");
        }
        self.thread_operator()?;
        let config = user_config(self.shared.cfg.owner_uid).ok_or("invalid_config")?;
        let mut rows = Vec::new();
        for a in conversation::accounts()?
            .iter()
            .filter(|a| a.active() && sel.is_none_or(|s| s == a.id || s == a.alias))
        {
            rows.push(metadata(a, &config));
        }
        if sel.is_some() && rows.is_empty() {
            return Err("account_not_found");
        }
        if serde_json::to_vec(&rows)
            .map_err(|_| "invalid_request")?
            .len()
            > 60_000
        {
            return Err("account_filter_required");
        }
        Ok(Reply::NativeAccounts { accounts: rows })
    }

    pub(super) fn native_models(&self, selector: &str, deadline: u64) -> Outcome<Reply> {
        if self.client {
            return Err("forbidden");
        }
        self.thread_operator()?;
        check(deadline)?;
        let all = conversation::accounts()?;
        let a = all
            .iter()
            .find(|a| a.active() && a.alias == selector)
            .or_else(|| all.iter().find(|a| a.id == selector))
            .ok_or("account_not_found")?;
        if !a.active() {
            return Err("account_unavailable");
        }
        let config = user_config(self.shared.cfg.owner_uid).ok_or("invalid_config")?;
        let until =
            Instant::now() + Duration::from_millis(deadline.saturating_sub(now()?).min(8000));
        let models = account_models(a, &config, until)?;
        Ok(Reply::NativeModels {
            account: selector.to_owned(),
            models,
        })
    }
}

pub(in crate::server) fn account_models(
    a: &Account,
    config: &poimen_config::Config,
    until: Instant,
) -> Outcome<Vec<String>> {
    let meta = metadata(a, config);
    let profile = a
        .profile
        .as_deref()
        .map(check_profile)
        .transpose()
        .map_err(|_| "account_unisolated")?;
    let _guard = CATALOG.try_lock().map_err(|_| "resource_capacity")?;
    let command = |name: &str| {
        config
            .vendors
            .get(name)
            .filter(|v| !v.disabled)
            .ok_or("unknown_vendor")
    };
    let models = match meta.backend.as_deref() {
        Some("codex-acp") => crate::adapters::native_catalog::codex(
            &command("codex")?.command,
            profile.as_deref(),
            a.access == Access::Subscription,
            until,
        )?,
        Some("claude-api-acp") => {
            let v = command("claude-api-acp")?;
            crate::adapters::native_catalog::claude(
                &v.command,
                &v.args,
                profile.as_deref().ok_or("account_unisolated")?,
                a.access == Access::Cloud,
                until,
            )?
        }
        _ => return Err("native_chat_unavailable"),
    };
    Ok(models)
}
