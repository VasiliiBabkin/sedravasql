#[path = "b39/linux.rs"]
mod linux;
#[allow(dead_code)]
#[path = "b38/paged.rs"]
mod paged;
#[path = "b39/protocol.rs"]
mod protocol;
use protocol::{commit, Publication};
use sedravasql_native_engine::{NativeChange, NativeMutation};
fn mutation(ns: &str, key: &str, rev: u64, value: Option<&str>) -> NativeMutation {
    NativeMutation {
        namespace: ns.into(),
        key: key.into(),
        expected_revision: rev,
        change: value.map_or(NativeChange::Delete, |v| NativeChange::Put(v.into())),
    }
}
fn batch(name: &str) -> Vec<NativeMutation> {
    match name {
        "seed" => vec![
            mutation("catalog", "a", 0, Some("original")),
            mutation("events", "e", 0, Some("created")),
        ],
        "change" => vec![
            mutation("catalog", "a", 1, Some("changed")),
            mutation("events", "e", 1, None),
            mutation("events", "f", 0, Some("work")),
        ],
        "different" => vec![mutation("catalog", "a", 1, Some("different"))],
        "stale" => vec![
            mutation("catalog", "a", 0, Some("bad")),
            mutation("events", "z", 0, Some("must not exist")),
        ],
        _ => panic!("unknown test batch"),
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() < 3 {
        return Err("init|inspect|commit ROOT [seed|change|different|stale]".into());
    }
    let mut disk = linux::Disk::open(
        std::path::Path::new(&args[2]),
        std::env::var("B39_CUT").ok(),
    )?;
    match args[1].as_str() {
        "init" => disk.init()?,
        "inspect" => {
            let s = disk.load()?;
            println!(
                "{}",
                serde_json::json!({"sequence":s.sequence(),"rows":s.rows.values().collect::<Vec<_>>(),"receipts":s.history})
            );
        }
        "commit" => {
            let name = args.get(3).ok_or("batch")?;
            let key = if name == "different" {
                "b39-change-request"
            } else {
                &format!("b39-{name}-request")
            };
            println!(
                "{}",
                serde_json::to_string(&commit(&mut disk, key, &batch(name))?)?
            );
        }
        _ => return Err("unknown command".into()),
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use protocol::State;
    use sedravasql_native_engine::{Error, NativeLog, Result, TransactionalStore};
    struct Memory(State);
    impl Publication for Memory {
        fn load(&mut self) -> Result<State> {
            State::decode(&self.0.bytes()?)
        }
        fn publish(&mut self, expected: u64, next: &State) -> Result<()> {
            if self.0.sequence() != expected {
                return Err(Error::Conflict("stale head".into()));
            }
            self.0 = State::decode(&next.bytes()?)?;
            Ok(())
        }
    }
    #[test]
    fn portable_model_and_native_parity() {
        let d = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut log = NativeLog::create(&d.path().join("native")).unwrap();
        let mut mem = Memory(State::default());
        for name in ["seed", "change", "change"] {
            let key = format!("b39-{name}-request");
            let ops = batch(name);
            assert_eq!(
                commit(&mut mem, &key, &ops).unwrap(),
                log.commit_batch(&key, &ops).unwrap()
            );
        }
        assert!(commit(&mut mem, "b39-change-request", &batch("different")).is_err());
        assert!(commit(&mut mem, "b39-stale-request", &batch("stale")).is_err());
        let state = mem.load().unwrap();
        assert_eq!(state.sequence(), 2);
        for row in state.rows.values() {
            assert_eq!(
                log.read(&row.namespace, &row.key).unwrap().as_ref(),
                Some(row)
            )
        }
        assert!(mem.publish(0, &state).is_err());
        let mut invalid = state.history.clone();
        invalid[1].receipt.entries[0].revision = 99;
        assert!(State::decode(&serde_json::to_vec(&invalid).unwrap()).is_err());
    }
    #[test]
    fn io_failure_poisons_handle_and_retry_resolves() {
        use std::os::unix::fs::PermissionsExt;
        for (stage, seq) in [
            ("fail-head_sync", 1),
            ("fail-rename", 2),
            ("fail-published", 2),
        ] {
            let d = tempfile::tempdir().unwrap();
            std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut disk = linux::Disk::open(d.path(), None).unwrap();
            disk.init().unwrap();
            commit(&mut disk, "b39-seed-request", &batch("seed")).unwrap();
            drop(disk);
            let mut disk = linux::Disk::open(d.path(), Some(stage.into())).unwrap();
            assert!(matches!(
                commit(&mut disk, "b39-change-request", &batch("change")),
                Err(Error::Io(_))
            ));
            assert!(disk.load().is_err());
            assert!(commit(&mut disk, "b39-change-request", &batch("change")).is_err());
            drop(disk);
            let mut disk = linux::Disk::open(d.path(), None).unwrap();
            assert_eq!(disk.load().unwrap().sequence(), seq);
            let receipt = commit(&mut disk, "b39-change-request", &batch("change")).unwrap();
            assert_eq!(receipt.replayed, seq == 2);
            assert_eq!(disk.load().unwrap().sequence(), 2);
        }
    }
    #[test]
    fn budget_replay_and_tombstone() {
        let mut mem = Memory(State::default());
        let ops = batch("seed");
        commit(&mut mem, "b39-seed-request", &ops).unwrap();
        commit(&mut mem, "b39-change-request", &batch("change")).unwrap();
        assert!(commit(
            &mut mem,
            "b39-reuse-old-id",
            &[mutation("events", "e", 0, Some("bad"))]
        )
        .is_err());
        for i in 2..protocol::MAX_COMMITS {
            commit(
                &mut mem,
                &format!("b39-fill-{i:04}"),
                &[mutation("test", &format!("k{i}"), 0, Some("x"))],
            )
            .unwrap();
        }
        assert!(commit(
            &mut mem,
            "b39-over-budget",
            &[mutation("test", "extra", 0, Some("x"))]
        )
        .is_err());
        assert!(commit(&mut mem, "b39-seed-request", &ops).unwrap().replayed);
    }
}
