//! Assemble legacy vector responses while keeping each RPC bounded.
use crate::{ErrorCode, PageCursor, RequestBody as Req, ResponseBody as Res};
use poimen_domain::bus::MessageId;

fn invalid() -> Res {
    Res::Error {
        code: ErrorCode::InvalidRequest,
        message: "invalid continuation from daemon".into(),
    }
}

fn advances(previous: Option<PageCursor>, cursor: PageCursor, last: Option<u64>) -> bool {
    cursor.after > 0
        && cursor.after < cursor.through
        && Some(cursor.after) == last
        && previous.is_none_or(|p| p.after < cursor.after && p.through == cursor.through)
}

/// Follow continuations only for an initial list or mailbox read. A later
/// error discards accumulated rows instead of exposing an incomplete result.
pub fn collect_pages<E>(
    request: Req,
    mut call: impl FnMut(Req) -> Result<Res, E>,
) -> Result<Res, E> {
    match request {
        Req::List => {
            let mut rows = Vec::new();
            let mut previous = None;
            loop {
                let request = previous.map_or(Req::List, |cursor| Req::ListAfter { cursor });
                match call(request)? {
                    Res::SessionsPage { sessions, cursor } => {
                        if !advances(previous, cursor, sessions.last().map(|s| s.id.number())) {
                            return Ok(invalid());
                        }
                        rows.extend(sessions);
                        previous = Some(cursor);
                    }
                    Res::Sessions { sessions } => {
                        rows.extend(sessions);
                        return Ok(Res::Sessions { sessions: rows });
                    }
                    other => return Ok(other),
                }
            }
        }
        Req::ReadMessages {
            workspace,
            pane,
            unread_only,
            mut limit,
        } => {
            let mut rows = Vec::new();
            let mut previous = None;
            loop {
                let request = match previous {
                    None => Req::ReadMessages {
                        workspace,
                        pane,
                        unread_only,
                        limit,
                    },
                    Some(cursor) => Req::ReadMessagesAfter {
                        workspace,
                        pane,
                        unread_only,
                        limit,
                        cursor,
                    },
                };
                match call(request)? {
                    Res::MessagesPage { messages, cursor } => {
                        let last = messages
                            .last()
                            .and_then(|m| m.id.parse::<MessageId>().ok())
                            .map(MessageId::number);
                        if !advances(previous, cursor, last)
                            || limit.is_some_and(|n| messages.len() >= n as usize)
                        {
                            return Ok(invalid());
                        }
                        limit = limit.map(|n| n - messages.len() as u32);
                        rows.extend(messages);
                        previous = Some(cursor);
                    }
                    Res::Messages { messages } => {
                        if limit.is_some_and(|n| messages.len() > n as usize) {
                            return Ok(invalid());
                        }
                        rows.extend(messages);
                        return Ok(Res::Messages { messages: rows });
                    }
                    other => return Ok(other),
                }
            }
        }
        other => call(other),
    }
}
