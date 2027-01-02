//! Assemble one response page. Include commas and leave room for the largest
//! request id, response type, array, two u64 cursor fields and length prefix.
use super::err;
use poimen_domain::topology::{Topology, WorkspaceId};
use poimen_protocol::{ErrorCode, MAX_FRAME_LEN, PageCursor, ResponseBody};
use poimen_protocol::{TopologyCursor, TopologyEntry};
use serde::Serialize;

const PAGE_BYTES: usize = if MAX_FRAME_LEN < 65_519 - 4 {
    MAX_FRAME_LEN
} else {
    65_519 - 4
};
const ENVELOPE: usize = 192;

pub(super) struct Page<T> {
    rows: Vec<T>,
    remaining: usize,
    last: u64,
    overflow: bool,
}

impl<T: Serialize> Page<T> {
    pub(super) fn new() -> Self {
        Self {
            rows: Vec::new(),
            remaining: PAGE_BYTES - ENVELOPE,
            last: 0,
            overflow: false,
        }
    }

    /// False leaves the next row for the next page, including its full ID.
    pub(super) fn push(&mut self, id: u64, row: T) -> bool {
        let fits = serde_json::to_vec(&row).ok().and_then(|bytes| {
            self.remaining
                .checked_sub(bytes.len() + usize::from(!self.rows.is_empty()))
        });
        let Some(remaining) = fits else {
            self.overflow = true;
            return false;
        };
        self.remaining = remaining;
        self.last = id;
        self.rows.push(row);
        true
    }

    pub(super) fn finish(
        self,
        through: u64,
        build: impl FnOnce(Vec<T>, Option<PageCursor>) -> ResponseBody,
    ) -> ResponseBody {
        if self.overflow && self.rows.is_empty() {
            return err(
                ErrorCode::FrameTooLarge,
                "one record exceeds the page budget",
            );
        }
        let cursor = self.overflow.then_some(PageCursor {
            after: self.last,
            through,
        });
        build(self.rows, cursor)
    }
}

/// Each row contains only two bounded numeric IDs. Even 512 worst-case
/// rows and their cursor fit one frame. Seek directly into the two maps.
pub(super) fn topology(
    topology: &Topology,
    cursor: Option<TopologyCursor>,
    scope: Option<WorkspaceId>,
) -> ResponseBody {
    use std::ops::Bound::{Excluded, Unbounded};
    let counters = topology.counters();
    let (start, next_workspace, next_tab) = match cursor {
        Some(c) => {
            if c.last.workspace.number() >= c.next_workspace
                || c.next_workspace > counters.next_workspace
                || c.next_tab > counters.next_tab
                || c.next_tab == 0
                || c.last
                    .tab
                    .is_some_and(|t| t.workspace() != c.last.workspace || t.number() >= c.next_tab)
            {
                return err(ErrorCode::InvalidRequest, "invalid topology cursor");
            }
            (c.last.workspace, c.next_workspace, c.next_tab)
        }
        None => (
            WorkspaceId::new(1),
            counters.next_workspace,
            counters.next_tab,
        ),
    };
    let mut entries = Vec::new();
    let mut push = |row| {
        if entries.len() == 512 {
            return false;
        }
        entries.push(row);
        true
    };
    let mut more = false;
    'outer: for (&workspace, tabs) in topology
        .workspaces()
        .range(start..WorkspaceId::new(next_workspace))
    {
        if scope.is_some_and(|ws| ws != workspace) {
            continue;
        }
        let resume = cursor.filter(|c| c.last.workspace == workspace);
        if resume.is_none()
            && !push(TopologyEntry {
                workspace,
                tab: None,
            })
        {
            more = true;
            break;
        }
        let lower = resume.and_then(|c| c.last.tab).map_or(Unbounded, Excluded);
        for &tab in tabs
            .range((lower, Unbounded))
            .take_while(|t| t.number() < next_tab)
        {
            if !push(TopologyEntry {
                workspace,
                tab: Some(tab),
            }) {
                more = true;
                break 'outer;
            }
        }
    }
    let next = more.then(|| TopologyCursor {
        last: *entries.last().unwrap(),
        next_workspace,
        next_tab,
    });
    ResponseBody::Topology { entries, next }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{SessionEntry, session_page};
    use poimen_domain::session::{Owner, Session, SessionId};
    use poimen_protocol::{RequestBody, Response, collect_pages, write_frame};
    use poimen_sdk::{AdmissionRequest, ResourceRole};
    use std::collections::BTreeMap;

    fn entry(n: u64) -> (SessionId, SessionEntry) {
        let id = SessionId::new(n);
        (
            id,
            SessionEntry {
                session: Session::new(id, Owner(42)),
                dir: Default::default(),
                reservation: AdmissionRequest {
                    role: ResourceRole::Worker,
                    estimated_bytes: 0,
                },
                child_pid: None,
                child_birth: None,
                holder: None,
                attempt: None,
                topology: None,
                seen_at_ms: None,
                drain: None,
                activity: None,
            },
        )
    }

    #[test]
    fn large_list_pages_in_id_order_without_following_new_sessions() {
        let mut registry: BTreeMap<_, _> = (1..=2400).map(entry).collect();
        let mut pages = 0;
        let result = collect_pages(RequestBody::List, |req| {
            let cursor = match req {
                RequestBody::List => None,
                RequestBody::ListAfter { cursor } => Some(cursor),
                other => panic!("unexpected {other:?}"),
            };
            let body = session_page(&registry, cursor, None);
            let mut wire = Vec::new();
            write_frame(
                &mut wire,
                &Response {
                    id: u64::MAX,
                    body: body.clone(),
                },
            )
            .unwrap();
            assert!(wire.len() <= 65_519);
            pages += 1;
            registry.extend([entry(2400 + pages)]);
            Ok::<_, ()>(body)
        })
        .unwrap();
        let ResponseBody::Sessions { sessions } = result else {
            panic!()
        };
        assert!(pages >= 3);
        assert!(sessions.iter().map(|s| s.id.number()).eq(1..=2400));
        assert!(matches!(
            session_page(
                &registry,
                Some(PageCursor {
                    after: 10,
                    through: 9
                }),
                None
            ),
            ResponseBody::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ));
    }

    #[test]
    fn envelope_reserve_covers_longest_cursor_and_ids() {
        let cursor = PageCursor {
            after: u64::MAX - 1,
            through: u64::MAX,
        };
        for body in [
            ResponseBody::SessionsPage {
                sessions: vec![],
                cursor,
            },
            ResponseBody::MessagesPage {
                messages: vec![],
                cursor,
            },
        ] {
            assert!(
                serde_json::to_vec(&Response { id: u64::MAX, body })
                    .unwrap()
                    .len()
                    <= ENVELOPE
            );
        }
    }

    #[test]
    fn repeated_cursor_is_an_error_instead_of_an_endless_read() {
        let mut calls = 0;
        let response = collect_pages(RequestBody::List, |_| {
            calls += 1;
            assert!(calls <= 2);
            Ok::<_, ()>(ResponseBody::SessionsPage {
                sessions: vec![entry(9).1.info()],
                cursor: PageCursor {
                    after: 9,
                    through: 12,
                },
            })
        })
        .unwrap();
        assert!(matches!(
            response,
            ResponseBody::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ));
    }
    #[test]
    fn topology_pages_bound_ids_and_do_not_pick_up_concurrent_allocations() {
        let mut tree = Topology::new(
            poimen_domain::topology::MachineId::local(),
            Default::default(),
        );
        let w = tree.allocate_workspace();
        for _ in 0..1023 {
            tree.allocate_tab(w).unwrap();
        }
        let empty = tree.allocate_workspace();
        let mut pages = 0;
        let result = collect_pages(RequestBody::ListTopology { cursor: None }, |request| {
            let RequestBody::ListTopology { cursor } = request else {
                panic!()
            };
            let body = topology(&tree, cursor, None);
            let mut wire = Vec::new();
            write_frame(
                &mut wire,
                &Response {
                    id: u64::MAX,
                    body: body.clone(),
                },
            )
            .unwrap();
            assert!(wire.len() <= 65519);
            tree.allocate_tab(w).unwrap();
            tree.allocate_tab(empty).unwrap();
            tree.allocate_workspace();
            pages += 1;
            Ok::<_, ()>(body)
        })
        .unwrap();
        let ResponseBody::Topology {
            entries,
            next: None,
        } = result
        else {
            panic!()
        };
        assert_eq!(pages, 3);
        assert_eq!(entries.len(), 1025);
        assert!(entries.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            entries.last(),
            Some(&TopologyEntry {
                workspace: empty,
                tab: None
            })
        );
        assert_eq!(entries[1023].tab.unwrap().number(), 1023);
    }
}
