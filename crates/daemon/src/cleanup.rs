//! An incomplete explicit stop outlives the direct PTY child. Never signal
//! processes from the receipt, even if a holder disappears during recovery.
use crate::holder_client::{terminate_holder, to_domain_exit};
use crate::store::attempts::Process;
use poimen_domain::session::{ExitStatus, SessionId};
use poimen_local::cleanup::{Receipt, read};
use poimen_sdk::ResourceGovernor;
use poimen_sdk::policy::CleanupReport;
use std::io;
use std::path::Path;

pub(crate) fn pending(dir: &Path, id: SessionId, holder: u32, child: u32) -> bool {
    match read(dir, &id.to_string(), holder, child) {
        Ok(Some(receipt)) => !receipt.complete(),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// A dead holder alone is insufficient proof after it reported survivors.
/// A PID that has been reused can delay release but can never be targeted.
pub(crate) fn may_retire(dir: &Path, id: SessionId, holder: u32, child: Option<u32>) -> bool {
    let Some(child) = child else { return true };
    match read(dir, &id.to_string(), holder, child) {
        Ok(Some(receipt)) => {
            (receipt.exit.is_some() || poimen_local::process_gone(child))
                && receipt
                    .surviving_pids
                    .into_iter()
                    .all(poimen_local::process_gone)
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

fn report(id: SessionId, receipt: Receipt) -> CleanupReport {
    let mut note = receipt.note;
    if receipt.reclaimed_bytes.is_none() {
        let text = note.get_or_insert_with(String::new);
        if !text.is_empty() {
            text.push_str(". ");
        }
        text.push_str("memory delta unavailable");
    }
    CleanupReport {
        session: id,
        capability: receipt.capability.into(),
        reaped_pids: receipt.reaped_pids,
        surviving_pids: receipt.surviving_pids,
        // The v1 SDK counter credits only measured savings.
        reclaimed_bytes: receipt.reclaimed_bytes.unwrap_or_default(),
        note,
    }
}

/// The caller serializes stop attempts per session without holding registry
/// or database locks. Report only newly published observations.
pub(crate) fn terminate(
    dir: &Path,
    id: SessionId,
    holder: &Process,
    child: u32,
    governor: &dyn ResourceGovernor,
) -> io::Result<ExitStatus> {
    let receipt = || read(dir, &id.to_string(), holder.pid, child);
    let previous = receipt()?.map_or(0, |r| r.revision);
    let response = terminate_holder(dir, id, holder, child);
    if let Some(result) = receipt()? {
        let complete = result.exit.filter(|_| result.surviving_pids.is_empty());
        let remaining = result.surviving_pids.len();
        if result.revision > previous {
            governor.record_cleanup(&report(id, result));
        }
        let Some(exit) = complete else {
            return Err(io::Error::other(format!(
                "cleanup incomplete ({remaining} survivors), retry poimen stop {id}"
            )));
        };
        response?;
        return Ok(to_domain_exit(exit));
    }
    // A previous v1 holder can still acknowledge a stop without metrics.
    response.map(|()| ExitStatus::Signal(9))
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::ExitInfo;
    use poimen_protocol::holder::HolderCleanupCapability;
    use std::{fs, process::Command};

    #[test]
    fn lost_holder_does_not_free_a_reservation_while_a_survivor_is_alive() {
        let dir = std::env::temp_dir().join(format!("poimen-lost-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&dir).unwrap();
        let mut survivor = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let id = SessionId::new(1);
        let receipt = Receipt {
            session: id.to_string(),
            holder_pid: 30,
            child_pid: 31,
            revision: 1,
            capability: HolderCleanupCapability::CgroupV2Delegated,
            reaped_pids: vec![31],
            surviving_pids: vec![survivor.id()],
            reclaimed_bytes: None,
            note: None,
            exit: Some(ExitInfo::Signal(9)),
        };
        receipt.publish(&dir).unwrap();
        assert!(!may_retire(&dir, id, 30, Some(31)));
        assert!(survivor.try_wait().unwrap().is_none());
        survivor.kill().unwrap();
        survivor.wait().unwrap();
        assert!(may_retire(&dir, id, 30, Some(31)));
        assert!(!may_retire(&dir, id, 32, Some(31)));
        fs::remove_dir_all(dir).unwrap();
    }
}
