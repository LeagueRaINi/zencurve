#![allow(
    clippy::unwrap_used,
    clippy::wildcard_enum_match_arm,
    clippy::type_complexity
)]

use super::*;
use std::time::Duration;
use zc_core::identity::{
    BoardIdKind, BoardIdentity, CpuIdKind, CpuIdentity, MachineIdentity, Secret,
};
use zc_core::{CoreInfo, FailClass, Generation, Topology};
use zc_tuner::{Command, Tuner};

mod machines;

/// The first machine of a fresh database (`identity("uuid-a", ..)` in `session`).
const A: MachineId = MachineId(1);

const CPU: &str = "AMD Ryzen 7 7700X 8-Core Processor";

/// A board with a strong id and a CPU identified by `cpu_id` (`ppin:…` or `cppc:…`).
fn identity(board_id: &str, cpu_id: &str) -> MachineIdentity {
    MachineIdentity {
        board: BoardIdentity {
            vendor: "ASUSTeK COMPUTER INC.".into(),
            name: "PRIME B650M-K".into(),
            id_kind: BoardIdKind::Uuid,
            id: Some(Secret::new(board_id)),
        },
        cpu: CpuIdentity {
            model_name: CPU.into(),
            family: 0x19,
            model: 0x61,
            stepping: 2,
            id_kind: if cpu_id.starts_with("cppc:") {
                CpuIdKind::Fingerprint
            } else {
                CpuIdKind::Ppin
            },
            id: Some(Secret::new(cpu_id)),
        },
    }
}

fn info() -> MachineInfo {
    MachineInfo {
        cpu_model: CPU.into(),
        bios_version: "3854".into(),
        kernel: "6.16".into(),
        stock_fingerprint: "bios=3854;memory_mhz=6000;cpu=test".into(),
    }
}

fn machine(store: &mut Store, id: &MachineIdentity) -> MachineId {
    match store.identify(id, UnixMillis(500)).unwrap() {
        MachineMatch::Known(m) | MachineMatch::Created(m) => m,
        MachineMatch::Undecided(m) => panic!("undecided {m:?}"),
    }
}

fn session_on(store: &mut Store, t: &Tuner, m: MachineId) -> SessionId {
    store
        .create_session(
            t.config(),
            &t.snapshot(),
            m,
            &info(),
            None,
            UnixMillis(1_000),
        )
        .unwrap()
}

fn topo() -> Topology {
    Topology {
        cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
        family: 0x19,
        model: 0x61,
        generation: Some(Generation::Zen4),
        cores: (0..2u16)
            .map(|i| CoreInfo {
                id: CoreId(i),
                cpus: vec![CpuId(u32::from(i))],
                ccd: 0,
                ccx: 0,
                max_mhz: Some(5400),
            })
            .collect(),
        x3d_ccds: vec![],
    }
}

fn tuner() -> Tuner {
    // (No stock benchmark: the first test is the search's, on one core.)
    let cfg = TunerConfig {
        preflight: false,
        benchmark: false,
        ..TunerConfig::default()
    };
    Tuner::new(cfg, &topo(), -50..=30, BTreeMap::new(), None).unwrap()
}

fn request(t: &mut Tuner) -> TestRequest {
    match t.next() {
        Command::Run(r) => r,
        other => panic!("{other:?}"),
    }
}

fn open(dir: &tempfile::TempDir) -> Store {
    Store::open(dir.path().join("zencurve.db")).unwrap()
}

fn session(store: &mut Store, t: &Tuner) -> SessionId {
    let m = machine(store, &identity("uuid-a", "ppin:0xa"));
    session_on(store, t, m)
}

fn count(store: &Store, table: &str) -> i64 {
    store
        .conn
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn mce_event(core: u16) -> MceEvent {
    MceEvent {
        boot: BootId("boot-a".into()),
        at: UnixMillis(5_000),
        cpu: Some(CpuId(u32::from(core))),
        core: Some(CoreId(core)),
        bank: Some(0),
        status: Some(0xdc20_4000_000d_0175),
        corrected: true,
        message: "[Hardware Error]: CPU:1 (19:61:2) MC0_STATUS[Over|CE|MiscV|AddrV|-|-|SyndV|CECC|-|-|-]: 0xdc204000000d0175".into(),
    }
}

/// I2: the pending row is durable across a reopen, and the journal holds at most one.
#[test]
fn pending_survives_reopen_and_is_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = tuner();
    let req = request(&mut t);
    let sid = {
        let mut store = open(&dir);
        let sid = session(&mut store, &t);
        store
            .begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_000))
            .unwrap();
        let again = store.begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_001));
        assert!(matches!(again, Err(StoreError::PendingExists { .. })));
        sid
    };
    let store = open(&dir);
    let p = store.pending(A).unwrap().unwrap();
    assert_eq!(
        p,
        PendingTest {
            session: sid,
            request: req,
            boot: BootId("boot-a".into()),
            started_at: UnixMillis(2_000)
        }
    );
}

/// finish_test is one transaction: a mismatched report or an insane snapshot changes
/// nothing; a good one logs, narrates, records MCEs, stores the snapshot and clears pending.
#[test]
fn finish_test_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut t = tuner();
    let sid = session(&mut store, &t);
    let before = store.session_snapshot(sid).unwrap().unwrap();
    let req = request(&mut t);
    store
        .begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_000))
        .unwrap();

    let report = TestReport {
        test_id: req.id,
        verdict: Verdict::Fail {
            core: CoreId(0),
            class: FailClass::Computation,
            message: "rounding".into(),
        },
        per_core: BTreeMap::new(),
        foreign_mce: vec![mce_event(1)],
        elapsed: Duration::from_secs(42),
        max_temp_c: Some(81.0),
        unattributed_mce: false,
        bench: None,
        coverage: None,
    };
    let outcome = t.record(&report);
    let (story, charged) = (outcome.narrative, outcome.charged);
    assert!(!story.is_empty());

    // Wrong test id: refused, nothing written.
    let wrong = TestReport {
        test_id: req.id + 1,
        ..report.clone()
    };
    assert!(matches!(
        store.finish_test(
            sid,
            &wrong,
            &t.snapshot(),
            &story,
            charged,
            UnixMillis(3_000)
        ),
        Err(StoreError::PendingMismatch { .. })
    ));
    // Insane snapshot: refused at the persistence boundary, nothing written.
    let mut bad = serde_json::to_value(t.snapshot()).unwrap();
    bad["state"]["cores"]["0"]["current_offset"] = serde_json::json!(500);
    let bad: TunerSnapshot = serde_json::from_value(bad).unwrap();
    assert!(matches!(
        store.finish_test(sid, &report, &bad, &story, charged, UnixMillis(3_000)),
        Err(StoreError::Snapshot(_))
    ));
    for table in ["test_log", "events", "mce_events"] {
        assert_eq!(count(&store, table), 0, "{table}");
    }
    assert!(store.pending(A).unwrap().is_some());
    assert_eq!(store.session_snapshot(sid).unwrap().unwrap(), before);

    store
        .finish_test(
            sid,
            &report,
            &t.snapshot(),
            &story,
            charged,
            UnixMillis(3_000),
        )
        .unwrap();
    assert!(store.pending(A).unwrap().is_none());
    assert_eq!(store.session_snapshot(sid).unwrap().unwrap(), t.snapshot());
    let detail = store.session(sid).unwrap().unwrap();
    assert_eq!(detail.tests.len(), 1);
    let row = &detail.tests[0];
    assert_eq!(
        (row.verdict.as_str(), row.cores.clone()),
        ("fail", vec![CoreId(0)])
    );
    assert_eq!(
        row.charged,
        Some(Some(CoreId(0))),
        "the core the tuner charged"
    );
    assert_eq!(
        row.offsets,
        BTreeMap::from([(CoreId(0), req.co[&CoreId(0)])])
    );
    assert_eq!(
        (row.started_at, row.ended_at),
        (UnixMillis(2_000), Some(UnixMillis(3_000)))
    );
    assert!(matches!(&row.outcome, TestOutcome::Report { report: r } if *r == report));
    assert_eq!(store.events_page(0, 100).unwrap().len(), story.len());
    let mce = store.mce_rows(sid).unwrap();
    assert_eq!(mce.len(), 1);
    assert_eq!(
        mce[0].event,
        mce_event(1),
        "the 64-bit MCA status survives the i64 column"
    );
}

/// Startup recovery: crash row + forensic MCE rows + narrative + snapshot, pending cleared.
#[test]
fn recovery_clears_pending_and_records_forensics() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut t = tuner();
    let sid = session(&mut store, &t);
    let req = request(&mut t);
    store
        .begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_000))
        .unwrap();
    let evidence = CrashEvidence {
        pending: req.clone(),
        pending_boot: BootId("boot-a".into()),
        pending_started: UnixMillis(2_000),
        rebooted: true,
        mce: vec![mce_event(0)],
        kernel_errors: vec!["Kernel panic - not syncing: Fatal machine check".into()],
        cold_cycle: None,
    };
    let outcome = t.recover(&evidence);
    store
        .finish_recovery(
            sid,
            &evidence,
            &t.snapshot(),
            &outcome,
            None,
            UnixMillis(9_000),
        )
        .unwrap();
    let story = outcome.narrative;
    assert!(store.pending(A).unwrap().is_none());
    let detail = store.session(sid).unwrap().unwrap();
    assert_eq!(detail.tests[0].verdict, "crash");
    assert!(matches!(detail.tests[0].outcome, TestOutcome::Crash { .. }));
    assert_eq!(detail.snapshot, Some(t.snapshot()));
    assert_eq!(
        store.mce_rows(sid).unwrap()[0].attribution,
        format!("crash forensics for test {}", req.id)
    );
    // The event log pages without gaps or repeats.
    let all = store.events_page(0, 1000).unwrap();
    assert_eq!(all.len(), story.len());
    let first = store.events_page(0, 1).unwrap();
    let rest = store.events_page(first[0].id, 1000).unwrap();
    assert_eq!(first.len() + rest.len(), all.len());
    assert_eq!(rest.first().map(|e| e.id), all.get(1).map(|e| e.id));
}

/// The crash label follows the tuner: a daemon restart is "interrupted", but a no-reboot
/// recovery that charged a crash penalty (uncorrected MCE) is a "crash".
#[test]
fn recovery_label_follows_the_tuners_verdict() {
    for (uncorrected_mce, label) in [(false, "interrupted"), (true, "crash")] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(&dir);
        let mut t = tuner();
        let sid = session(&mut store, &t);
        let req = request(&mut t);
        store
            .begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_000))
            .unwrap();
        let mce = uncorrected_mce.then(|| MceEvent {
            corrected: false,
            ..mce_event(0)
        });
        let evidence = CrashEvidence {
            pending: req.clone(),
            pending_boot: BootId("boot-a".into()),
            pending_started: UnixMillis(2_000),
            rebooted: false,
            mce: mce.into_iter().collect(),
            kernel_errors: Vec::new(),
            cold_cycle: None,
        };
        let outcome = t.recover(&evidence);
        store
            .finish_recovery(
                sid,
                &evidence,
                &t.snapshot(),
                &outcome,
                None,
                UnixMillis(9_000),
            )
            .unwrap();
        assert_eq!(store.session(sid).unwrap().unwrap().tests[0].verdict, label);
    }
}

/// An unreadable pending row does not brick the store: it can be discarded (raw text
/// returned for the log) and tests begin again.
#[test]
fn a_corrupt_pending_row_can_be_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut t = tuner();
    let sid = session(&mut store, &t);
    let req = request(&mut t);
    store
        .begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_000))
        .unwrap();
    store
        .conn
        .execute("UPDATE pending_test SET request_json = '{torn'", [])
        .unwrap();
    assert!(store.pending(A).is_err());
    let raw = store.pending_raw(A).unwrap().unwrap();
    assert_eq!(
        (raw.session, raw.request_json.as_str(), raw.boot_id.as_str()),
        (sid, "{torn", "boot-a")
    );
    let outcome = t.recover_unreadable(&raw.request_json);
    assert!(t.status().cores.iter().all(|c| c.crash_count == 0));
    let removed = store
        .discard_pending_and_park(sid, &t.snapshot(), &outcome.narrative, UnixMillis(3_000))
        .unwrap();
    assert_eq!(removed, Some(raw));
    assert!(store.pending(A).unwrap().is_none());
    assert_eq!(store.session_snapshot(sid).unwrap().unwrap(), t.snapshot());
    assert_eq!(
        store.events_page(0, 1000).unwrap().len(),
        outcome.narrative.len()
    );
    assert!(matches!(t.next(), zc_tuner::Command::Paused { .. }));
    store
        .begin_test(sid, &req, &BootId("boot-b".into()), UnixMillis(4_000))
        .unwrap();
}

/// Reopening never re-applies a migration and keeps the data.
#[test]
fn migrations_are_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let t = tuner();
    let sid = {
        let mut store = open(&dir);
        session(&mut store, &t)
    };
    for _ in 0..2 {
        let mut store = open(&dir);
        assert_eq!(
            store.schema_versions().unwrap(),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        assert_eq!(store.latest_session().unwrap().unwrap().id, sid);
        store
            .set_status(sid, SessionStatus::Paused, Some("owner"), UnixMillis(7))
            .unwrap();
        store.set_bios_version(sid, "3901", UnixMillis(8)).unwrap();
    }
    let store = open(&dir);
    let s = store.latest_session().unwrap().unwrap();
    assert_eq!(
        (s.status, s.status_reason.as_deref()),
        (SessionStatus::Paused, Some("owner"))
    );
    assert_eq!(s.bios_version, "3901");
    assert!(matches!(
        open(&dir).set_bios_version(SessionId(sid.0 + 1), "3901", UnixMillis(9)),
        Err(StoreError::UnknownSession(_))
    ));
}

/// A session saved by another build is recognized without a typed parse and stopped in one
/// transaction; its snapshot is left exactly as that build wrote it.
#[test]
fn a_session_from_another_build_is_stopped_without_touching_its_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut t = tuner();
    let sid = session(&mut store, &t);
    let req = request(&mut t);
    store
        .begin_test(sid, &req, &BootId("boot-a".into()), UnixMillis(2_000))
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET snapshot_json = json_set(snapshot_json, '$.version', 2, '$.state', json('{}')) WHERE id = ?1",
            [sid.0],
        )
        .unwrap();
    let old: String = store
        .conn
        .query_row(
            "SELECT snapshot_json FROM sessions WHERE id = ?1",
            [sid.0],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        store.session_snapshot(sid).is_err(),
        "unreadable by this build"
    );
    assert_eq!(store.snapshot_version(sid).unwrap(), Some(2));
    let removed = store
        .discard_pending_and_stop(sid, "saved by an older zencurve version", UnixMillis(3_000))
        .unwrap();
    assert_eq!(
        removed.map(|r| r.test_id),
        Some(i64::try_from(req.id).unwrap())
    );
    assert!(store.pending(A).unwrap().is_none());
    let s = store.latest_session().unwrap().unwrap();
    assert_eq!(
        (s.status, s.status_reason.as_deref()),
        (
            SessionStatus::Stopped,
            Some("saved by an older zencurve version")
        )
    );
    let events = store.events_page(0, 10).unwrap();
    assert_eq!((events.len(), events[0].level), (1, Level::Error));
    let now: String = store
        .conn
        .query_row(
            "SELECT snapshot_json FROM sessions WHERE id = ?1",
            [sid.0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(now, old);
}

/// A session stored before `bench_margin_steps` existed ran its benchmark, and keeps its
/// sheet, at the old margin of 2; a session of today keeps today's default.
#[test]
fn a_stored_session_without_a_margin_keeps_the_old_margin() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let t = tuner();
    let new = session(&mut store, &t);
    let margin = |store: &Store, sid| {
        let r = store.session_results(sid).unwrap().unwrap();
        (r.default_margin, r.results.map(|r| r.bench.margin_steps))
    };
    let today = TunerConfig::default().bench_margin_steps;
    assert_eq!(margin(&store, new), (today, Some(today)));
    let old = session(&mut store, &t);
    store
        .conn
        .execute(
            "UPDATE sessions SET config_json = json_remove(config_json, '$.bench_margin_steps'),
                 results_json = json_remove(results_json, '$.bench.margin_steps') WHERE id = ?1",
            [old.0],
        )
        .unwrap();
    assert_eq!(margin(&store, old), (2, Some(2)));
    store
        .conn
        .execute(
            "UPDATE sessions SET results_json = json_remove(results_json, '$.bench') WHERE id = ?1",
            [old.0],
        )
        .unwrap();
    assert_eq!(margin(&store, old), (2, Some(2)));
}

/// The power-off option is per session, durable, and refused for an unknown session.
#[test]
fn poweroff_option_survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let t = tuner();
    let sid = {
        let mut store = open(&dir);
        let sid = session(&mut store, &t);
        assert!(!store.latest_session().unwrap().unwrap().poweroff_when_done);
        store
            .set_poweroff_when_done(sid, true, UnixMillis(5))
            .unwrap();
        sid
    };
    let mut store = open(&dir);
    assert!(store.latest_session().unwrap().unwrap().poweroff_when_done);
    assert!(matches!(
        store.set_poweroff_when_done(SessionId(sid.0 + 1), true, UnixMillis(6)),
        Err(StoreError::UnknownSession(_))
    ));
}
