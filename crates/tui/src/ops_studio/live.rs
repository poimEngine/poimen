//! Merge only members of the subscribed run. Reattaching starts at zero and
//! replaces the map from the daemon's durable records.
use super::OpsStudio;
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) fn member_state<'a>(member: &'a Value, run: &'a str) -> &'a str {
    let state = member["state"].as_str().unwrap_or(run);
    if matches!(state, "done" | "cancelled" | "failed") {
        state
    } else if matches!(run, "stopped" | "done" | "failed") {
        run
    } else if member["blocked_reason"].is_string() {
        "blocked"
    } else {
        state
    }
}

impl OpsStudio {
    pub(crate) fn live_cursor(&self, uid: &str) -> u64 {
        if self.selected_run_detail["run_uid"].as_str() == Some(uid) {
            self.selected_run_detail["cursor"].as_u64().unwrap_or(0)
        } else {
            0
        }
    }

    pub fn apply_live_page(&mut self, after: u64, mut page: Value) -> Result<bool, String> {
        let uid = self
            .current_run()
            .and_then(|r| r["run_uid"].as_str())
            .ok_or("No run selected")?;
        if page["run_uid"].as_str() != Some(uid) || after != self.live_cursor(uid) {
            return Err("Run selection changed".into());
        }
        let cursor = page["cursor"]
            .as_u64()
            .filter(|c| *c >= after)
            .ok_or("Invalid run cursor")?;
        let changes = page["agents"].as_array().ok_or("Missing run members")?;
        let selected = self.selected_run_detail["agents"]
            .get(self.selected_member)
            .and_then(|row| row["agent_name"].as_str())
            .map(str::to_owned);
        if after > 0 && changes.is_empty() && page["more"] != true {
            page["agents"] = self.selected_run_detail["agents"].take();
            self.selected_run_detail = page;
            return Ok(false);
        }
        let mut rows = BTreeMap::new();
        if after > 0
            && let Some(previous) = self.selected_run_detail["agents"].as_array()
        {
            for row in previous {
                rows.insert(
                    row["agent_name"]
                        .as_str()
                        .ok_or("Missing member")?
                        .to_owned(),
                    row.clone(),
                );
            }
        }
        for row in changes {
            rows.insert(
                row["agent_name"]
                    .as_str()
                    .ok_or("Missing member")?
                    .to_owned(),
                row.clone(),
            );
        }
        let more = page["more"] == true;
        if more && cursor == after {
            return Err("Run cursor did not advance".into());
        }
        self.selected_member = selected
            .and_then(|name| rows.keys().position(|n| *n == name))
            .unwrap_or(self.selected_member.min(rows.len().saturating_sub(1)));
        page["agents"] = Value::Array(rows.into_values().collect());
        self.selected_run_detail = page;
        Ok(more)
    }
}
