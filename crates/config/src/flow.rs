use serde::Deserialize;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct FlowLimits {
    pub demand_driven: bool,
    pub max_ready: u32,
    pub max_concurrent: u32,
    pub topic_ttl_secs: u64,
    pub max_attempts: u32,
    pub max_turns: u32,
    pub stream_buffer_bytes: u64,
    pub artifact_quota_bytes: u64,
    pub retention_days: u32,
    attempts_set: bool,
    topic_ttl_set: bool,
}

impl Default for FlowLimits {
    fn default() -> Self {
        Self {
            demand_driven: false,
            max_ready: 128,
            max_concurrent: 4,
            topic_ttl_secs: 3_600,
            max_attempts: 3,
            max_turns: 32,
            stream_buffer_bytes: 65_536,
            artifact_quota_bytes: 1_073_741_824,
            retention_days: 30,
            attempts_set: false,
            topic_ttl_set: false,
        }
    }
}

impl FlowLimits {
    /// Freeze the effective limit into the executable copy. Unconfigured legacy runs retain their original graph.
    pub fn bound_attempts(&self, flow: &mut poimen_domain::flow::Flow, demand_driven: bool) {
        if !demand_driven && !self.attempts_set {
            return;
        }
        if flow
            .max_attempts
            .unwrap_or(poimen_domain::flow::DEFAULT_MAX_ATTEMPTS)
            > self.max_attempts
        {
            flow.max_attempts = Some(self.max_attempts);
        }
        for node in &mut flow.nodes {
            if node.max_attempts.is_some_and(|n| n > self.max_attempts) {
                node.max_attempts = Some(self.max_attempts);
            }
        }
    }

    pub fn topic_lifetime(&self, demand_driven: bool) -> Option<u64> {
        (demand_driven || self.topic_ttl_set).then_some(self.topic_ttl_secs)
    }

    pub const KEYS: [&'static str; 9] = [
        "flow.demand_driven",
        "flow.max_ready",
        "flow.max_concurrent",
        "flow.topic_ttl_secs",
        "flow.max_attempts",
        "flow.max_turns",
        "flow.stream_buffer_bytes",
        "flow.artifact_quota_bytes",
        "flow.retention_days",
    ];
    pub fn value(&self, key: &str) -> Option<String> {
        Some(match key {
            "flow.demand_driven" => self.demand_driven.to_string(),
            "flow.max_ready" => self.max_ready.to_string(),
            "flow.max_concurrent" => self.max_concurrent.to_string(),
            "flow.topic_ttl_secs" => self.topic_ttl_secs.to_string(),
            "flow.max_attempts" => self.max_attempts.to_string(),
            "flow.max_turns" => self.max_turns.to_string(),
            "flow.stream_buffer_bytes" => self.stream_buffer_bytes.to_string(),
            "flow.artifact_quota_bytes" => self.artifact_quota_bytes.to_string(),
            "flow.retention_days" => self.retention_days.to_string(),
            _ => return None,
        })
    }
}

#[derive(Debug, Default, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FlowPatch {
    pub(crate) demand_driven: Option<bool>,
    pub(crate) max_ready: Option<u32>,
    pub(crate) max_concurrent: Option<u32>,
    pub(crate) topic_ttl_secs: Option<u64>,
    pub(crate) max_attempts: Option<u32>,
    pub(crate) max_turns: Option<u32>,
    pub(crate) stream_buffer_bytes: Option<u64>,
    pub(crate) artifact_quota_bytes: Option<u64>,
    pub(crate) retention_days: Option<u32>,
}

impl FlowPatch {
    pub(crate) fn validate(
        &self,
        ceiling: Option<&FlowLimits>,
    ) -> Result<(), (&'static str, String)> {
        if self.demand_driven == Some(true) && ceiling.is_some_and(|c| !c.demand_driven) {
            return Err((
                "flow.demand_driven",
                "enable demand-driven scheduling in user configuration first".into(),
            ));
        }
        fn check<T: Ord + std::fmt::Display>(
            key: &'static str,
            value: Option<T>,
            min: T,
            max: T,
            ceiling: Option<T>,
        ) -> Result<(), (&'static str, String)> {
            let Some(value) = value else {
                return Ok(());
            };
            if value < min || value > max {
                return Err((key, format!("expected {min} through {max}, got {value}")));
            }
            if let Some(limit) = ceiling
                && value > limit
            {
                return Err((
                    key,
                    format!("{value} exceeds the effective ceiling {limit}"),
                ));
            }
            Ok(())
        }
        check(
            "flow.max_ready",
            self.max_ready,
            1,
            65_536,
            ceiling.map(|c| c.max_ready),
        )?;
        check(
            "flow.max_concurrent",
            self.max_concurrent,
            1,
            1_024,
            ceiling.map(|c| c.max_concurrent),
        )?;
        check(
            "flow.topic_ttl_secs",
            self.topic_ttl_secs,
            1,
            2_592_000,
            ceiling.map(|c| c.topic_ttl_secs),
        )?;
        check(
            "flow.max_attempts",
            self.max_attempts,
            1,
            64,
            ceiling.map(|c| c.max_attempts),
        )?;
        check(
            "flow.max_turns",
            self.max_turns,
            1,
            4_096,
            ceiling.map(|c| c.max_turns),
        )?;
        check(
            "flow.stream_buffer_bytes",
            self.stream_buffer_bytes,
            1_024,
            16_777_216,
            ceiling.map(|c| c.stream_buffer_bytes),
        )?;
        check(
            "flow.artifact_quota_bytes",
            self.artifact_quota_bytes,
            1_024,
            1_099_511_627_776,
            ceiling.map(|c| c.artifact_quota_bytes),
        )?;
        check(
            "flow.retention_days",
            self.retention_days,
            1,
            3_650,
            ceiling.map(|c| c.retention_days),
        )?;
        Ok(())
    }
    pub(crate) fn apply(self, base: FlowLimits) -> FlowLimits {
        FlowLimits {
            demand_driven: self.demand_driven.unwrap_or(base.demand_driven),
            max_ready: self.max_ready.unwrap_or(base.max_ready),
            max_concurrent: self.max_concurrent.unwrap_or(base.max_concurrent),
            topic_ttl_secs: self.topic_ttl_secs.unwrap_or(base.topic_ttl_secs),
            max_attempts: self.max_attempts.unwrap_or(base.max_attempts),
            max_turns: self.max_turns.unwrap_or(base.max_turns),
            stream_buffer_bytes: self.stream_buffer_bytes.unwrap_or(base.stream_buffer_bytes),
            artifact_quota_bytes: self
                .artifact_quota_bytes
                .unwrap_or(base.artifact_quota_bytes),
            retention_days: self.retention_days.unwrap_or(base.retention_days),
            attempts_set: base.attempts_set || self.max_attempts.is_some(),
            topic_ttl_set: base.topic_ttl_set || self.topic_ttl_secs.is_some(),
        }
    }
}
