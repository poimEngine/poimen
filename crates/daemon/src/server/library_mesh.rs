//! Operator commands and the authenticated peer endpoint use the same daemon writer.
use super::{Shared, delegation, err, lock, membership_conflict_block, unwanted_soon};
use crate::store::library_mesh::Error;
use poimen_protocol::{
    ErrorCode, ResponseBody,
    delegation::{DelegationReply, DelegationRequest},
    library_mesh::*,
};
use std::sync::Arc;

fn reason(e: Error) -> (ErrorCode, &'static str) {
    match e {
        Error::Forbidden => (ErrorCode::PermissionDenied, "library access denied"),
        Error::Conflict => (
            ErrorCode::InvalidState,
            "library head changed; review the current heads",
        ),
        Error::Quota => (ErrorCode::ResourceCapacity, "library quota exceeded"),
        Error::Invalid(message) => (ErrorCode::InvalidRequest, message),
        Error::Storage(_) => (ErrorCode::Internal, "library storage error"),
    }
}

pub(super) fn paired(shared: &Shared, peer: &str) -> bool {
    shared.netd.get().is_some_and(|net|matches!(net.call(poimen_protocol::RequestBody::MeshStatus,std::time::Duration::from_secs(2)),
        Ok(ResponseBody::MeshNetwork{members,..}) if members.iter().any(|id|id==peer)))
}

pub(super) fn serve(shared: &Shared, peer: &str, request: PeerRequest) -> DelegationReply {
    if !paired(shared, peer) {
        return DelegationReply::Refused {
            code: "forbidden".into(),
            message: "device is not paired".into(),
        };
    }
    match lock(&shared.store).library_serve(peer, request) {
        Ok(answer) => DelegationReply::LibraryV1 {
            answer: Box::new(answer),
        },
        Err(e) => {
            let forbidden = matches!(e, Error::Forbidden);
            let (_, message) = reason(e);
            DelegationReply::Refused {
                code: if forbidden {
                    "forbidden"
                } else {
                    "library_error"
                }
                .into(),
                message: message.into(),
            }
        }
    }
}

pub(super) fn handle(shared: &Arc<Shared>, cmd: Command) -> ResponseBody {
    let result = match cmd {
        Command::Bind { scope, root } => {
            lock(&shared.store)
                .mesh_bind(&scope, &root)
                .map(|_| Answer::Status {
                    status: "bound".into(),
                })
        }
        Command::Grant {
            peer,
            scope,
            rights,
        } => {
            let eligible = rights != Rights::default() && paired(shared, &peer);
            let result = {
                let db = lock(&shared.store);
                let current = match db.library_rights(&peer, &scope) {
                    Ok(r) => r,
                    Err(e) => {
                        let (code, msg) = reason(e);
                        return err(code, msg);
                    }
                };
                let widening = (rights.read && !current.read)
                    || (rights.write && !current.write)
                    || (rights.execute && !current.execute)
                    || (rights.remote_account && !current.remote_account);
                if widening && let Some(blocked) = membership_conflict_block(shared) {
                    return blocked;
                }
                if widening && !eligible {
                    return err(ErrorCode::PermissionDenied, "device is not paired");
                }
                db.library_grant(&peer, &scope, rights)
            };
            if result.is_ok()
                && let Some(netd) = shared.netd.get()
            {
                if rights == Rights::default() {
                    unwanted_soon(shared, netd, &peer);
                } else {
                    netd.allow(&peer);
                }
            }
            result.map(|_| Answer::Grants { rights })
        }
        Command::Grants { peer, scope } => lock(&shared.store)
            .library_rights(&peer, &scope)
            .map(|rights| Answer::Grants { rights }),
        Command::Status { peer, scope } => lock(&shared.store)
            .library_cache(&peer, &scope, None)
            .map(|status| Answer::Status { status }),
        Command::Review { scope, left, right } => {
            lock(&shared.store).mesh_review(&scope, &left, &right)
        }
        Command::Local { request } => lock(&shared.store).library_local(request),
        Command::Save {
            scope,
            id,
            revision,
        } => lock(&shared.store).mesh_edit(&scope, Transfer::Offer { id, revision }),
        Command::SaveChunk {
            scope,
            id,
            offset,
            data,
        } => lock(&shared.store).mesh_edit(&scope, Transfer::Append { id, offset, data }),
        Command::Remote { peer, request } => {
            if !crate::valid_peer(&peer) {
                return err(ErrorCode::InvalidRequest, "invalid mesh peer");
            }
            let scope = match &request {
                PeerRequest::Discover { .. } => None,
                PeerRequest::Transfer { scope, .. } => Some(scope.clone()),
            };
            let remote = delegation::call_peer(
                shared,
                &peer,
                &DelegationRequest::LibraryV1 {
                    request: Box::new(request),
                },
            );
            let (status, answer) = match remote {
                Ok(DelegationReply::LibraryV1 { answer }) => ("authorized", Ok(*answer)),
                Ok(DelegationReply::Refused { code, .. }) if code == "forbidden" => {
                    ("access_denied", Err(Error::Forbidden))
                }
                Ok(DelegationReply::Refused { .. }) => {
                    return err(ErrorCode::InvalidState, "peer refused library operation");
                }
                _ => (
                    "unavailable",
                    Err(Error::Invalid("peer unavailable or incompatible")),
                ),
            };
            if let Some(scope) = scope
                && let Err(e) = lock(&shared.store).library_cache(&peer, &scope, Some(status))
            {
                let (code, msg) = reason(e);
                return err(code, msg);
            }
            answer
        }
    };
    match result {
        Ok(answer) => ResponseBody::LibraryMesh {
            answer: Box::new(answer),
        },
        Err(e) => {
            let (code, msg) = reason(e);
            err(code, msg)
        }
    }
}
