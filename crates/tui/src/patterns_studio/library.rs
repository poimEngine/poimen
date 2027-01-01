//! Revision-aware authoring through the daemon's negotiated flow library.
use super::*;
use poimen_sdk::{
    ControlClient,
    library::{Answer, Command, Edit, Entry, Format, MAX_PAGE, Scope},
};
use std::time::{Duration, Instant};

pub(super) struct Library {
    client: ControlClient,
    seat: poimen_sdk::PoimenClient,
    workspace: String,
    project: Scope,
    pub(super) paged: bool,
    pub(super) offset: u32,
    pub(super) total: u32,
    cache: std::rc::Rc<std::cell::RefCell<gallery::Cache>>,
    entries: BTreeMap<(PatternTier, String), Entry>,
    matches: std::collections::BTreeSet<(PatternTier, String)>,
    accounts: Result<Vec<poimen_config::accounts::Account>, String>,
    grants: Result<poimen_config::bindings::MachineBindings, String>,
    deleted: Vec<(PatternTier, Entry)>,
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}
impl Library {
    pub(super) fn proposal_ceiling(
        &self,
        root: &Path,
        cwd: &Path,
        requires_bindings: bool,
    ) -> Result<Option<poimen_config::PermissionCeiling>, String> {
        // A grant can be narrowed or revoked while an assistant is responding.
        let current = poimen_config::bindings::MachineBindings::load(root)?;
        let Some(grant) = current.workspace.get(&self.workspace) else {
            if requires_bindings
                || self
                    .grants
                    .as_ref()
                    .is_ok_and(|g| g.workspace.contains_key(&self.workspace))
            {
                return Err("Missing workspace binding grant for this project".into());
            }
            return Ok(None);
        };
        if grant.cwd != cwd {
            return Err("Workspace binding grant belongs to another project".into());
        }
        poimen_config::PermissionCeiling::parse_str(&grant.ceiling)
            .map(Some)
            .ok_or_else(|| "Invalid workspace permission ceiling".into())
    }

    pub(super) fn select_for_task(&mut self, task: &str, name: &str) -> Result<(), String> {
        use poimen_protocol::{RequestBody, ResponseBody, coordination::TaskAction};
        let reply = self
            .seat
            .call_until(
                RequestBody::Backlog {
                    workspace: self.workspace.parse().map_err(|_| "Invalid workspace")?,
                    action: Box::new(TaskAction::SelectPattern {
                        id: task.into(),
                        name: name.into(),
                    }),
                },
                deadline(),
            )
            .map_err(|e| e.to_string())?;
        match reply {
            ResponseBody::Backlog { .. } => Ok(()),
            ResponseBody::Error { message, .. } => Err(message),
            _ => Err("Unexpected task response".into()),
        }
    }

    pub(super) fn assistants(&mut self) -> Result<Vec<String>, String> {
        let accounts = self
            .client
            .native_accounts_until(None, deadline())
            .map_err(|e| e.to_string())?;
        Ok(accounts
            .into_iter()
            .filter(|a| a.installed)
            .filter_map(|a| Some(format!("{} / {} / {}", a.backend?, a.alias, a.id)))
            .collect())
    }

    fn scope(&self, tier: PatternTier) -> Result<Scope, String> {
        match tier {
            PatternTier::Project => Ok(self.project.clone()),
            PatternTier::User => Ok(Scope::User),
            PatternTier::Builtin => Ok(Scope::Bundled),
        }
    }
    pub(super) fn command(&mut self, tier: PatternTier, cmd: Command) -> Result<Answer, String> {
        self.client
            .library_until(&self.workspace, &self.scope(tier)?, cmd, deadline())
            .map_err(|e| e.to_string())
    }
    fn page(
        &mut self,
        tier: PatternTier,
        query: &str,
        deleted: bool,
    ) -> Result<Vec<Entry>, String> {
        let mut cursor = None;
        let mut result = Vec::new();
        loop {
            let Answer::Page { entries, next, .. } = self.command(
                tier,
                Command::List {
                    query: query.into(),
                    cursor,
                    limit: MAX_PAGE as u8,
                    deleted,
                },
            )?
            else {
                return Err("Unexpected library page".into());
            };
            result.extend(entries);
            cursor = next;
            if cursor.is_none() {
                return Ok(result);
            }
        }
    }

    pub(super) fn search(&mut self, query: &str) -> Result<(), String> {
        let mut matches = std::collections::BTreeSet::new();
        if !query.is_empty() {
            for tier in [PatternTier::Project, PatternTier::User] {
                matches.extend(
                    self.page(tier, query, false)?
                        .into_iter()
                        .map(|e| (tier, e.name)),
                );
            }
        }
        self.matches = matches;
        Ok(())
    }

    pub(super) fn name_for_id(&mut self, id: &str) -> Option<String> {
        let uid = id.parse::<poimen_sdk::control::Uuid>().ok()?;
        if self.paged {
            for tier in [
                PatternTier::Project,
                PatternTier::User,
                PatternTier::Builtin,
            ] {
                if let Ok(Answer::Content { entry, .. }) = self.command(
                    tier,
                    Command::Open {
                        id: uid,
                        revision: None,
                        offset: 0,
                    },
                ) {
                    return Some(entry.name);
                }
            }
        }
        self.entries
            .values()
            .find(|e| e.id == uid)
            .map(|e| e.name.clone())
    }

    pub(super) fn found(&self, p: &ResolvedPattern) -> bool {
        self.matches.contains(&(p.tier, p.name.clone()))
    }

    pub(super) fn catalog(
        &mut self,
        root: &Path,
        cwd: &Path,
    ) -> Result<Vec<ResolvedPattern>, String> {
        let mut entries = BTreeMap::new();
        let mut deleted = Vec::new();
        let mut all = Vec::new();
        for (tier, scope) in [
            (PatternTier::Project, PatternScope::Project),
            (PatternTier::User, PatternScope::User),
        ] {
            self.command(tier, Command::Refresh)?;
            for entry in self.page(tier, "", true)? {
                if entry.deleted {
                    deleted.push((tier, entry));
                    continue;
                }
                let path = scope.dir(root, cwd).join(format!(
                    "{}.{}",
                    entry.name,
                    entry.format.extension()
                ));
                let flow = patterns::load(&path)?;
                all.push(ResolvedPattern {
                    name: entry.name.clone(),
                    tier,
                    layers: vec![tier],
                    path: Some(path),
                    flow,
                });
                entries.insert((tier, entry.name.clone()), entry);
            }
        }
        for (&name, flow) in poimen_config::builtin_typed_templates() {
            all.push(ResolvedPattern {
                name: name.into(),
                tier: PatternTier::Builtin,
                layers: vec![PatternTier::Builtin],
                path: None,
                flow: flow.clone(),
            });
        }
        let mut layers = BTreeMap::<String, Vec<PatternTier>>::new();
        for p in &all {
            layers.entry(p.name.clone()).or_default().push(p.tier);
        }
        for p in &mut all {
            p.layers = layers[&p.name].clone();
        }
        self.entries = entries;
        self.deleted = deleted;
        Ok(all)
    }

    fn reconcile(&mut self, tier: PatternTier, dir: &Path) -> Result<(), String> {
        let changes = self
            .cache
            .borrow_mut()
            .watches
            .entry(tier)
            .or_default()
            .drain(dir);
        let result =
            match changes {
                gallery::Changes::Full => self.command(tier, Command::Refresh).map(|_| ()),
                gallery::Changes::Names(names) => names.into_iter().try_for_each(|name| match self
                    .client
                    .flow_head_until(&self.workspace, &self.scope(tier)?, &name, deadline())
                {
                    Ok(_) => Ok(()),
                    Err(poimen_sdk::ControlError::Rejected { code, .. }) if code == "not_found" => {
                        Ok(())
                    }
                    Err(e) => Err(e.to_string()),
                }),
            };
        if result.is_err() {
            self.cache.borrow_mut().watches.remove(&tier);
        }
        result
    }

    fn gallery_page(
        &mut self,
        tier: PatternTier,
        query: &str,
        offset: u32,
        anchor: Option<&str>,
    ) -> Result<gallery::Page, String> {
        let query = if tier.as_str().contains(&query.to_ascii_lowercase()) {
            ""
        } else {
            query
        };
        let cached = self.cache.borrow().page(tier, query, offset, anchor);
        if let Some(page) = cached {
            match self.command(
                tier,
                Command::Changes {
                    after: page.snapshot,
                    limit: 1,
                },
            ) {
                Ok(Answer::Changes { entries, .. }) if entries.is_empty() => return Ok(page),
                _ => self.cache.borrow_mut().invalidate(tier),
            }
        }
        let Answer::Gallery {
            rows,
            total,
            position,
            snapshot,
        } = self.command(
            tier,
            Command::Gallery {
                query: query.into(),
                offset,
                anchor: anchor.map(str::to_owned),
            },
        )?
        else {
            return Err("Unexpected gallery response".into());
        };
        let page = gallery::Page {
            rows,
            total,
            position,
            snapshot,
        };
        self.cache
            .borrow_mut()
            .insert(tier, query, offset, anchor, page.clone());
        Ok(page)
    }

    pub(super) fn window(
        &mut self,
        root: &Path,
        cwd: &Path,
        query: &str,
        requested_offset: u32,
        anchor: Option<(Option<PatternTier>, &str)>,
    ) -> Result<Vec<gallery::GalleryRow>, String> {
        use gallery::WINDOW_ROWS;
        self.reconcile(PatternTier::Project, &PatternScope::Project.dir(root, cwd))?;
        self.reconcile(PatternTier::User, &PatternScope::User.dir(root, cwd))?;
        let mut scopes = Vec::new();
        let mut total = 0;
        let mut found = None;
        for tier in [
            PatternTier::Project,
            PatternTier::User,
            PatternTier::Builtin,
        ] {
            let seek = anchor
                .filter(|(t, _)| found.is_none() && t.is_none_or(|t| t == tier))
                .map(|(_, name)| name);
            let page = self.gallery_page(tier, query, 0, seek)?;
            if let Some(pos) = page.position {
                found = Some(total + pos);
            }
            let end = total + page.total;
            scopes.push((tier, total, end, page));
            total = end;
        }
        let offset = found
            .unwrap_or(requested_offset)
            .min(total.saturating_sub(1))
            / WINDOW_ROWS
            * WINDOW_ROWS;
        let mut rows = Vec::new();
        let mut entries = BTreeMap::new();
        for (tier, start, end, first) in scopes {
            let mut pos = offset.max(start);
            let stop = end.min(offset + WINDOW_ROWS);
            let snapshot = first.snapshot;
            let mut first = Some(first);
            while pos < stop {
                let page = if pos == start {
                    first.take().unwrap()
                } else {
                    self.gallery_page(tier, query, pos - start, None)?
                };
                if page.snapshot != snapshot || page.rows.is_empty() {
                    return Err("Library changed while paging. Reopen the gallery.".into());
                }
                for poimen_sdk::library::GalleryEntry {
                    entry,
                    event_driven,
                } in page.rows.into_iter().take((stop - pos) as usize)
                {
                    rows.push(gallery::GalleryRow {
                        name: entry.name.clone(),
                        tier,
                        event_driven,
                        resolved: None,
                    });
                    entries.insert((tier, entry.name.clone()), entry);
                    pos += 1;
                }
            }
        }
        self.total = total;
        self.offset = offset;
        self.entries = entries;
        Ok(rows)
    }

    pub(super) fn template_flow(&mut self, name: &str) -> Result<Flow, String> {
        poimen_config::validate_slug(name)?;
        for tier in [
            PatternTier::Project,
            PatternTier::User,
            PatternTier::Builtin,
        ] {
            let scope = self.scope(tier)?;
            let entry = match self
                .client
                .flow_head_until(&self.workspace, &scope, name, deadline())
            {
                Ok(head) => head,
                Err(poimen_sdk::ControlError::Rejected { code, .. }) if code == "not_found" => {
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            let (_, source) = self
                .client
                .open_flow_until(
                    &self.workspace,
                    &scope,
                    entry.id,
                    Some(entry.revision),
                    deadline(),
                )
                .map_err(|e| e.to_string())?;
            return match entry.format {
                Format::Toml => patterns::parse_toml(&source),
                Format::Json => patterns::parse_json(source.as_bytes()),
            };
        }
        Err(format!("Unknown template {name:?}"))
    }

    pub(super) fn hydrate(
        &mut self,
        root: &Path,
        cwd: &Path,
        tier: PatternTier,
        name: &str,
    ) -> Result<(ResolvedPattern, draft::Draft), String> {
        let head = self.head(tier, name)?;
        let dir = match tier {
            PatternTier::Project => Some(PatternScope::Project),
            PatternTier::User => Some(PatternScope::User),
            PatternTier::Builtin => None,
        };
        let path = dir.map(|scope| {
            scope
                .dir(root, cwd)
                .join(format!("{name}.{}", head.format.extension()))
        });
        let layers = patterns::pattern_layers(root, cwd, name)?
            .into_iter()
            .map(|(tier, _)| tier)
            .collect();
        let resolve = |flow| ResolvedPattern {
            name: name.into(),
            tier,
            path,
            layers,
            flow,
        };
        if let Some(draft) = self.cache.borrow().preview(tier, head.revision) {
            return Ok((resolve(draft.graph().clone()), draft));
        }
        let (_, source) = self
            .client
            .open_flow_until(
                &self.workspace,
                &self.scope(tier)?,
                head.id,
                Some(head.revision),
                deadline(),
            )
            .map_err(|e| e.to_string())?;
        let flow = match head.format {
            Format::Json => patterns::parse_json_unchecked(source.as_bytes()),
            Format::Toml => patterns::parse_toml_unchecked(&source),
        }?;
        let p = resolve(flow);
        let draft = draft::Draft::from_file(&p, Some(source))?;
        self.cache
            .borrow_mut()
            .remember_preview(tier, head.revision, &draft);
        Ok((p, draft))
    }

    pub(super) fn binding_status(&self, flow: &Flow, config: &Config) -> String {
        let Ok(accounts) = &self.accounts else {
            return "Account registry unavailable".into();
        };
        let grant = if flow.requires_bindings() {
            let Ok(grants) = &self.grants else {
                return "Local binding grants unavailable".into();
            };
            let Some(grant) = grants.workspace.get(&self.workspace).filter(
                |g| matches!(&self.project, Scope::Project{root} if g.cwd == Path::new(root)),
            ) else {
                return "Missing workspace binding grant for this project".into();
            };
            Some(grant)
        } else {
            None
        };
        let mut missing = Vec::new();
        for n in &flow.nodes {
            let vendor = n
                .vendor
                .as_deref()
                .or_else(|| config.roles.get(&n.role).map(|r| r.vendor.as_str()));
            if let Some(vendor) = vendor {
                let selected = grant
                    .and_then(|g| g.accounts.get(&n.id))
                    .map(String::as_str);
                let required_billing = n.requires.as_ref().and_then(|r| r.billing.as_deref());
                let account = poimen_config::accounts::pick(
                    accounts,
                    vendor,
                    selected,
                    Some(&self.workspace),
                );
                if !matches!(account, Ok(Some(a)) if required_billing.is_none_or(|billing| poimen_config::accounts::Access::parse(billing) == Some(a.access)))
                {
                    missing.push(format!("{} ({vendor})", n.id));
                }
            }
        }
        if missing.is_empty() {
            "Registered accounts match; model and access review at launch".into()
        } else {
            format!("Missing account bindings: {}", missing.join(", "))
        }
    }

    pub(super) fn head(&self, tier: PatternTier, name: &str) -> Result<Entry, String> {
        self.entries
            .get(&(tier, name.to_owned()))
            .cloned()
            .ok_or_else(|| "No indexed revision. Reopen the library.".into())
    }

    pub(super) fn read(&mut self, p: &ResolvedPattern) -> Result<draft::Draft, String> {
        let head = self.head(p.tier, &p.name)?;
        let (_, source) = self
            .client
            .open_flow_until(
                &self.workspace,
                &self.scope(p.tier)?,
                head.id,
                Some(head.revision),
                deadline(),
            )
            .map_err(|e| e.to_string())?;
        draft::Draft::from_file(p, Some(source))
    }

    pub(super) fn save(
        &mut self,
        tier: PatternTier,
        name: &str,
        source: &str,
        base: Option<Entry>,
    ) -> Result<(), String> {
        let edit = Edit {
            id: base.as_ref().map(|e| e.id),
            base: base.as_ref().map(|e| e.revision),
            name: name.into(),
            format: Format::Toml,
            tags: base.map(|e| e.tags).unwrap_or_default(),
        };
        let scope = self.scope(tier)?;
        self.client
            .save_flow_until(&self.workspace, &scope, edit, source, deadline())
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

impl PatternsStudio {
    pub fn attach_library(&mut self, socket: &Path, workspace: String) -> Result<(), String> {
        let client = ControlClient::connect_until(socket, deadline()).map_err(|e| e.to_string())?;
        if !client.supports(poimen_sdk::library::CAPABILITY) {
            return Err("Daemon does not advertise flow_library".into());
        }
        let root = self.cwd.canonicalize().map_err(|e| e.to_string())?;
        let mut seat = poimen_sdk::PoimenClient::connect_until(socket, deadline())
            .map_err(|e| e.to_string())?;
        if let Ok(ws) = workspace.parse()
            && let Ok(poimen_protocol::ResponseBody::EventRun { data }) =
                seat.call(poimen_protocol::RequestBody::EventRun {
                    action: poimen_protocol::coordination::EventRunAction::List {
                        workspace: Some(ws),
                    },
                })
        {
            for row in data["runs"].as_array().into_iter().flatten() {
                if let (Some(name), Some(ms)) =
                    (row["pattern_name"].as_str(), row["created_at_ms"].as_i64())
                {
                    self.last_used
                        .entry(name.into())
                        .and_modify(|old| *old = (*old).max(ms))
                        .or_insert(ms);
                }
            }
        }
        let cache = gallery::workspace_cache(socket, &workspace, &self.config_root, &root);
        self.library = Some(Library {
            paged: client.supports(poimen_sdk::library::GALLERY_CAPABILITY),
            offset: 0,
            total: 0,
            cache,
            client,
            seat,
            workspace,
            project: Scope::Project {
                root: root.to_str().ok_or("Invalid project path")?.into(),
            },
            entries: BTreeMap::new(),
            deleted: Vec::new(),
            matches: Default::default(),
            grants: poimen_config::bindings::MachineBindings::load(&self.config_root),
            accounts: poimen_config::accounts::load_accounts(
                &poimen_config::accounts::accounts_file(&self.config_root),
            )
            .map_err(|e| e.to_string()),
        });
        self.reload_patterns(None)
    }

    pub(super) fn library_rename(&mut self) {
        if self.library.is_none() {
            self.notice = "Select a connected workspace to rename a pattern".into();
            return;
        }
        if self.dirty {
            self.notice = "Save the draft before renaming".into();
            return;
        }
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let Some(p) = self.current_pattern() else {
            return;
        };
        self.form = Some(StudioForm::fields(
            FormKind::Rename,
            format!("Rename {}", p.name),
            vec![FormField::text(
                "New name",
                "",
                "New slug in the same scope",
            )],
        ));
    }

    pub(super) fn library_restore(&mut self) {
        if self.dirty {
            self.notice = "Save the draft before restoring".into();
            return;
        }
        let Some(lib) = self.library.as_mut() else {
            self.notice = "Connect to the flow library to restore revisions".into();
            return;
        };
        if lib.paged {
            let mut deleted = Vec::new();
            for tier in [PatternTier::Project, PatternTier::User] {
                match lib.page(tier, "", true) {
                    Ok(entries) => {
                        deleted.extend(entries.into_iter().filter(|e| e.deleted).map(|e| (tier, e)))
                    }
                    Err(e) => {
                        self.notice = e;
                        return;
                    }
                }
            }
            lib.deleted = deleted;
        }
        let items = lib
            .deleted
            .iter()
            .map(|(t, e)| format!("{} / {} / {}", t.as_str(), e.name, e.id))
            .collect::<Vec<_>>();
        if items.is_empty() {
            self.notice = "No deleted patterns".into();
            return;
        }
        self.form = Some(StudioForm::fields(
            FormKind::Restore,
            "Restore deleted revision",
            vec![FormField::choice(
                "Pattern",
                &items[0],
                items.clone(),
                "Restores the version preceding deletion",
            )],
        ));
    }

    pub(super) fn change_library(&mut self, form: &StudioForm) -> Result<StudioEffect, String> {
        let choice = self.current_pattern().map(|p| (p.tier, p.name.clone()));
        let lib = self.library.as_mut().ok_or("Connect to the flow library")?;
        let (tier, name, cmd) = match form.kind {
            FormKind::Rename => {
                let (tier, old) = choice.ok_or("Select a pattern")?;
                let head = lib.head(tier, &old)?;
                let name = form.val(0).trim().to_owned();
                poimen_config::validate_slug(&name)?;
                (
                    tier,
                    name.clone(),
                    Command::Rename {
                        id: head.id,
                        base: head.revision,
                        name,
                    },
                )
            }
            FormKind::Restore => {
                let id = form
                    .val(0)
                    .rsplit(" / ")
                    .next()
                    .ok_or("Missing deleted pattern")?;
                let (tier, e) = lib
                    .deleted
                    .iter()
                    .find(|(_, e)| e.id.to_string() == id)
                    .ok_or("Unknown deleted pattern")?;
                (
                    *tier,
                    e.name.clone(),
                    Command::Restore {
                        id: e.id,
                        base: e.revision,
                        revision: e.parent.ok_or("No retained parent")?,
                    },
                )
            }
            _ => return Err("Unknown library operation".into()),
        };
        lib.command(tier, cmd)?;
        self.filter.clear();
        self.reload_patterns(Some(&name))?;
        Ok(StudioEffect::PatternsChanged)
    }
    pub(super) fn library_revision(&self) -> Option<String> {
        let p = self.current_pattern()?;
        self.library
            .as_ref()?
            .head(p.tier, &p.name)
            .ok()
            .map(|e| e.revision.to_string())
    }
}
