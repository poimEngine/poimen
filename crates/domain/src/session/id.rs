use std::fmt;
use std::str::FromStr;

/// Stable session identifier, rendered as `s<number>`. The daemon allocates numbers and never reuses them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

/// Identifier of an attached client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(pub u64);

/// The user that owns a session, as a numeric Unix user id. No OS handle is kept here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Owner(pub u32);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseIdError(pub String);

impl SessionId {
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    pub const fn number(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s{}", self.0)
    }
}

impl FromStr for SessionId {
    type Err = ParseIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s
            .strip_prefix('s')
            .ok_or_else(|| ParseIdError(s.to_owned()))?;
        // Reject "s", "s+1", "s-1" and leading zeros so every id has exactly one spelling.
        if digits.is_empty()
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || (digits.len() > 1 && digits.starts_with('0'))
        {
            return Err(ParseIdError(s.to_owned()));
        }
        digits
            .parse()
            .map(Self)
            .map_err(|_| ParseIdError(s.to_owned()))
    }
}
