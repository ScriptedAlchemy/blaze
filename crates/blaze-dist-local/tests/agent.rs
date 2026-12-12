//! The agent over the real carrier and the real cache server, with a batch compiler standing in
//! for the code generator: what a daemon's unit does, without a front end.

#![no_std]

mod common;

use common::{DrivenConnector, TestClock};
use core::convert::Infallible;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use blaze_dist::admission::{Admission, AdmissionConfig, ExecutorPhase, Waiting};
use blaze_dist::holder::HolderConfig;
use blaze_dist::jobs::{CompletionMode, Effect as JobEffect, ExecutionConfig, Jobs};
use blaze_dist::work::WorkConfig;
use blaze_dist_local::Error;
use blaze_dist_local::agent::{self, Emission, Grant, Granted, NEED, Source, Unit};
use blaze_dist_local::blobs::Blobs;
use blaze_dist_local::client::{Client, ConnectOpts};
use blaze_dist_local::coordinator::Config as CarrierConfig;
use blaze_dist_local::pack::{Pack, Value, ValueRef};
use blaze_dist_local::protocol::{Answer, ClientFrame, Command, ServerFrame, submission};
use blaze_dist_local::server::{Server, random_id};
use blaze_dist_local::sys::{
    JoinHandle, Mutex, Receiver, RecvTimeoutError, Sender, SystemClock, TcpListener, TcpStream, TempDir, channel,
    create_dir_all, scope, sleep, spawn, unlink_path,
};
use blaze_own::{Arc, BTreeMap, BTreeSet, Vec, format_in};
use blaze_wire::{
    Attempt, Digest, ExecutionId, LocalPolicy, Namespace, PrNamespace, Reservation, WireAlloc,
    WireString, WireVec,
};

const TRIPLE: &str = "test-triple";

fn test_alloc() -> WireAlloc {
    blaze_own::testing::heap().shared()
}

#[derive(Debug)]
struct TestError(WireString);

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_str())
    }
}

impl core::error::Error for TestError {}

struct World {
    socket: WireString,
    blobs: Blobs,
    connector: DrivenConnector,
    clock: Arc<TestClock, WireAlloc>,
    effects: Arc<Mutex<WireVec<(u64, ExecutionId, JobEffect)>>, WireAlloc>,
    serve_stop: blaze_serve::ShutdownHandle,
    serve_thread: Option<JoinHandle<'static, ()>>,
    dir: TempDir,
    alloc: WireAlloc,
}

impl Drop for World {
    fn drop(&mut self) {
        self.connector.shutdown();
        self.serve_stop.stop();
        if let Some(thread) = self.serve_thread.take() {
            let _ = thread.join();
        }
        let _ = unlink_path(self.socket.as_str());
    }
}

impl World {
    fn client(&self) -> Client<DrivenConnector> {
        Client::connect(ConnectOpts {
            connector: self.connector.clone(),
            socket: self.socket.as_str(),
            nonce: random_id().unwrap(),
            alloc: self.alloc,
        }).unwrap()
    }
}

fn world(executors: u32, work: WorkConfig) -> World {
    let alloc = test_alloc();
    let mut namespaces = Vec::with_capacity_in(usize::try_from(executors).unwrap(), alloc);
    for _ in 0..executors {
        namespaces.push(Namespace::Main);
    }
    world_with(&namespaces, work, CarrierConfig::default())
}

fn world_with(namespaces: &[Namespace], work: WorkConfig, carrier: CarrierConfig) -> World {
    let execution = ExecutionConfig { work, completion: CompletionMode::PublishedWork, ..Default::default() };
    world_for_execution(namespaces, execution, carrier)
}

fn world_for_execution(namespaces: &[Namespace], execution: ExecutionConfig, carrier: CarrierConfig) -> World {
    world_from(WorldOptions { namespaces, execution, carrier, workers: StartWorkers::OnAssignment })
}

enum StartWorkers {
    OnAssignment,
    OnClaim,
}

struct WorldOptions<'a> {
    namespaces: &'a [Namespace],
    execution: ExecutionConfig,
    carrier: CarrierConfig,
    workers: StartWorkers,
}

fn world_from(options: WorldOptions<'_>) -> World {
    let WorldOptions { namespaces, execution, carrier, workers } = options;
    let alloc = test_alloc();
    let dir = TempDir::new("ba", alloc).unwrap();
    let store = dir.join("blobs");
    create_dir_all(store.as_str()).unwrap();
    let serve_config = blaze_serve::Config::at(store.as_str(), 0, alloc);
    let serve = blaze_serve::Server::bind(serve_config, alloc).unwrap();
    let address = serve.local_addr();
    let serve_stop = serve.shutdown_handle().unwrap();
    let serve_thread = spawn(
        move || {
            let _ = serve.run();
        },
        alloc,
    )
    .unwrap();

    let mut admission = Admission::new(AdmissionConfig::default(), alloc);
    let executors = u32::try_from(namespaces.len()).unwrap();
    let capacity = Reservation {
        memory: u64::from(executors),
        cpus: executors,
        disk: u64::from(executors),
    };
    admission.add_machine("machine", agent::platform(TRIPLE), capacity.clone());
    for (at, namespace) in namespaces.iter().enumerate() {
        let executor = match namespace {
            Namespace::Main => admission.add_builder(0, "machine", NEED, alloc).unwrap(),
            Namespace::Pr(_) => {
                // A PR slot is created by real admission and kept idle after its setup job.
                // Reserving every slot for Main would leave this namespace waiting forever.
                let execution = ExecutionId(u64::try_from(at).unwrap() + 1);
                admission
                    .enqueue(Waiting {
                        execution,
                        namespace: namespace.clone(),
                        platform: agent::platform(TRIPLE),
                        need: NEED,
                        at: 0,
                    })
                    .unwrap();
                let mut admitted = admission.admit(0, alloc);
                assert_eq!(admitted.len(), 1, "the fixture's PR slot must fit its machine");
                let admitted = admitted.pop().unwrap();
                assert!(admitted.created);
                assert_eq!(admitted.execution, execution);
                assert_eq!(&admitted.namespace, namespace);
                admission.finished(0, &admitted.executor, execution, Attempt(1));
                admitted.executor
            }
        };
        let slot = admission.executor(&executor).unwrap();
        assert_eq!(&slot.namespace, namespace);
        assert_eq!(slot.phase, ExecutorPhase::Ready);
        assert_eq!(slot.busy, None);
        assert_eq!(slot.reservation, NEED);
    }
    assert_eq!(admission.used("machine"), capacity);
    admission.check().unwrap();
    let jobs = Jobs::new(admission, execution, alloc);
    let jobs = match workers {
        StartWorkers::OnAssignment => jobs,
        StartWorkers::OnClaim => jobs.start_on_claim(),
    };
    let socket = dir.join("a.sock");
    let clock = Arc::new_in(TestClock::default(), alloc);
    let effects = Arc::new_in(Mutex::new(Vec::new_in(alloc)), alloc);
    let (effect_clock, recorded) = (clock.clone(), effects.clone());
    let server = Server::bind(
        socket.as_str(),
        jobs,
        carrier,
        clock.clone(),
        move |events: &mut dyn Iterator<Item = (ExecutionId, JobEffect)>| {
            let mut log = recorded.lock();
            for (execution, effect) in events {
                assert!(log.len() < 65_536, "the World effect transcript exceeded its bound");
                log.push((effect_clock.current(), execution, effect));
            }
        },
        alloc,
    )
    .unwrap();
    let connector = DrivenConnector::new(server, clock.clone(), alloc);
    World {
        socket,
        blobs: Blobs { address, timeout: Duration::from_secs(30), alloc },
        connector,
        clock,
        effects,
        serve_stop,
        serve_thread: Some(serve_thread),
        dir,
        alloc,
    }
}

// A cold JIT can pause either side of a compiler gate before its first
// message. Supervise those channels with the real operation budget. Protocol
// time still advances only when the fixture drives the connector.
const AGENT_LIMIT: Duration = Duration::from_secs(120);

fn config(world: &World, blobs: &Blobs) -> agent::Config<DrivenConnector> {
    let alloc = blobs.alloc;
    agent::Config {
        connector: world.connector.clone(),
        socket: world.socket.clone(),
        blobs: blobs.clone(),
        claimant: random_id().unwrap(),
        platform: agent::platform(TRIPLE),
        local: LocalPolicy::Never,
        namespace: Namespace::Main,
        source: [0; 32],
        deadline: AGENT_LIMIT,
        holder: HolderConfig { heartbeat_ms: 50, retry_ms: 500, idle_ms: 5 },
        poll: Duration::from_millis(5),
    }
}

fn unit(tag: u8, count: u8, alloc: WireAlloc) -> Unit {
    let mut names = Vec::with_capacity_in(usize::from(count), alloc);
    for at in 0..count {
        names.push([at; 32]);
    }
    Unit { spec: [tag; 32], names }
}

fn value_of(name: &Digest, alloc: WireAlloc) -> Value {
    let mut bytes = Vec::with_capacity_in(16, alloc);
    bytes.resize(16, name[0]);
    Value { key: *name, kind: 1, bytes }
}

/// Compiles what it is granted, slowly enough for another executor to come, and says what.
#[derive(Clone)]
struct Compiler {
    names: WireVec<Digest>,
    log: Arc<Mutex<BTreeMap<usize, usize, WireAlloc>>, WireAlloc>,
    who: usize,
    entered: Arc<AtomicUsize, WireAlloc>,
    wait_for: usize,
    alloc: WireAlloc,
}

impl Granted for Compiler {
    type Error = Infallible;

    fn compile(&mut self, names: &[usize]) -> Result<Grant, Self::Error> {
        let alloc = self.alloc;
        self.entered.fetch_add(1, Ordering::SeqCst);
        // Each executor's first grant waits for the other's, so the split is not a race.
        for _ in 0..2_000 {
            if self.entered.load(Ordering::SeqCst) >= self.wait_for {
                break;
            }
            sleep(Duration::from_millis(5));
        }
        let mut log = self.log.lock();
        for at in names {
            assert!(log.insert(*at, self.who).is_none(), "{at} was compiled twice");
        }
        let mut values = Vec::with_capacity_in(names.len(), alloc);
        let mut emissions = Vec::with_capacity_in(names.len(), alloc);
        for at in names {
            values.push(value_of(&self.names[*at], alloc));
            emissions.push(Emission::plain(self.names[*at]));
        }
        Ok(Grant {
            values,
            compiled: u64::try_from(names.len()).unwrap(),
            stored: 0,
            emissions,
        })
    }
}

#[test]
fn two_agents_split_a_unit_and_both_get_all_of_it() {
    let world = world(2, WorkConfig { grant_roots: 1, ..Default::default() });
    let alloc = world.alloc;
    let unit = unit(1, 12, alloc);
    let log = Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc);
    let entered = Arc::new_in(AtomicUsize::new(0), alloc);
    let never = AtomicBool::new(false);
    let arrived: WireVec<_> = scope(alloc, |s| {
        let mut threads = Vec::with_capacity_in(2, alloc);
        for who in 0..2 {
            let (world, unit, never) = (&world, &unit, &never);
            let mut compiler = Compiler {
                names: unit.names.clone(),
                log: log.clone(),
                who,
                entered: entered.clone(),
                wait_for: 2,
                alloc,
            };
            threads.push(
                s.spawn(move || {
                    agent::run(&config(world, &world.blobs), unit, &mut compiler, never)
                        .unwrap()
                })
                .unwrap(),
            );
        }
        let mut out = Vec::with_capacity_in(threads.len(), alloc);
        for thread in threads {
            out.push(thread.join().unwrap());
        }
        out
    });
    let log = log.lock();
    assert_eq!(log.len(), 12, "every function was compiled, once");
    let mut workers = BTreeSet::new_in(alloc);
    workers.extend(log.values().copied());
    assert_eq!(workers.len(), 2, "both executors compiled: {log:?}");
    for it in &arrived {
        assert_eq!(it.source, Source::Executed);
        assert_eq!(it.values.len(), 12, "each got the values of both");
        for name in &unit.names {
            let mut expected = Vec::with_capacity_in(16, alloc);
            expected.resize(16, name[0]);
            assert_eq!(it.values[name], (1, expected));
        }
    }
    assert_eq!(arrived[0].execution, arrived[1].execution, "one execution of one unit");
}

/// A compiler that takes one grant and then its process is gone: its result never comes.
struct Vanishes(WireAlloc);

impl Granted for Vanishes {
    type Error = TestError;

    fn compile(&mut self, _: &[usize]) -> Result<Grant, Self::Error> {
        Err(TestError(WireString::from_str_in("this executor's compile failed", self.0)))
    }
}

#[test]
fn a_batch_given_back_leaves_its_names_to_the_build() {
    let world = world(1, WorkConfig { grant_roots: 4, ..Default::default() });
    let alloc = world.alloc;
    let unit = unit(2, 4, alloc);
    let never = AtomicBool::new(false);
    let mut vanishes = Vanishes(alloc);
    let arrived = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut vanishes as &mut dyn Granted<Error = TestError>,
        &never,
    )
    .unwrap();
    assert!(arrived.values.is_empty(), "nothing was committed: the final build compiles them");
}

#[test]
fn a_unit_with_no_names_still_has_one_tail_owner() {
    let world = world(1, WorkConfig::default());
    let alloc = world.alloc;
    let unit = Unit { spec: [31; 32], names: Vec::new_in(alloc) };
    let never = AtomicBool::new(false);
    let arrived = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut Vanishes(alloc),
        &never,
    )
    .unwrap();
    assert!(arrived.values.is_empty());
    assert_eq!(arrived.source, Source::Executed);
    assert!(arrived.execution.is_some());
}

#[test]
fn a_published_unit_schedules_nothing() {
    let world = world(1, WorkConfig::default());
    let alloc = world.alloc;
    let unit = unit(3, 3, alloc);
    let never = AtomicBool::new(false);
    let mut compiler = Compiler {
        names: unit.names.clone(),
        log: Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc),
        who: 0,
        entered: Arc::new_in(AtomicUsize::new(0), alloc),
        wait_for: 1,
        alloc,
    };
    let extra =
        Value { key: [200; 32], kind: 2, bytes: Vec::from_slice_in(b"a static", alloc) };
    let mut complete = WithTail { compiler: &mut compiler, extra: extra.clone() };
    let first = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut complete,
        &never,
    )
    .unwrap();
    assert_eq!(first.compiled_here, 3);

    // No coordinator is reachable at this socket: a published unit never asks it.
    let unreachable = world.dir.join("nothing-here.sock");
    let mut absent = config(&world, &world.blobs);
    absent.socket = unreachable;
    let second = agent::run(
        &absent,
        &unit,
        &mut compiler,
        &never,
    )
    .unwrap();
    assert_eq!(second.source, Source::Published);
    assert_eq!(second.compiled_here, 0);
    assert_eq!(second.values.len(), 4, "the work and what the build made beyond it");
    assert_eq!(second.values[&extra.key], (2, extra.bytes));
}

#[test]
fn a_committed_pack_the_server_lost_refuses_without_compiling() {
    let world = world(1, WorkConfig::default());
    let alloc = world.alloc;
    let unit = unit(4, 2, alloc);
    let never = AtomicBool::new(false);
    let mut values = Vec::new_in(alloc);
    values.push(value_of(&[9; 32], alloc));
    let pack = Pack::of(values, alloc).unwrap();
    world.blobs.put_pack(&pack, alloc).unwrap();
    let list = blaze_wire::pack_list::encode(&[pack.reference.clone()], alloc);
    world.blobs.publish(&unit.spec, &list, alloc).unwrap();
    let pack_hex = format_in!(alloc, "{}", blaze_wire::json::hex(&pack.reference.pack));
    let rel = format_in!(alloc, "blobs/packs/{pack_hex}.pack");
    let path = world.dir.join(rel.as_str());
    unlink_path(path.as_str()).unwrap();
    let mut compiler = Compiler {
        names: unit.names.clone(),
        log: Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc),
        who: 0,
        entered: Arc::new_in(AtomicUsize::new(0), alloc),
        wait_for: 1,
        alloc,
    };
    for policy in [LocalPolicy::Never, LocalPolicy::Fallback] {
        let error = agent::run(
            &config(&world, &world.blobs),
            &unit,
            &mut compiler,
            &never,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Committed(why) if why.contains(pack_hex.as_str())),
            "{error}"
        );
        assert!(agent::decide(&policy, error, alloc).is_err());
    }
    assert_eq!(compiler.entered.load(Ordering::SeqCst), 0, "a committed absence must not compile");
    assert!(compiler.log.lock().is_empty());
    assert_eq!(world.blobs.published(&unit.spec, alloc).unwrap().unwrap(), list);
    // Remove only the fault: the same manifest is readable again without any compilation.
    world.blobs.put_pack(&pack, alloc).unwrap();
    let restored = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut compiler,
        &never,
    )
    .unwrap();
    assert_eq!(restored.source, Source::Published);
    assert_eq!(compiler.entered.load(Ordering::SeqCst), 0);
}

/// The invariant: while a real phase-pack GET is held across the default lead-loss window,
/// accepted agent heartbeats preserve the original attempt; suppressing those same bytes
/// loses and fences that lead before its tail can publish.
#[test]
fn a_slow_phase_pack_download_keeps_the_original_lead_alive() {
    held_phase_pack(HeartbeatDelivery::Live);
}

#[test]
fn the_oracle_catches_suppressed_heartbeats_during_a_phase_pack_download() {
    held_phase_pack(HeartbeatDelivery::Suppressed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeartbeatDelivery {
    Live,
    Suppressed,
}

#[derive(Debug)]
struct HeartbeatObservation {
    at_ms: u64,
    produced: usize,
    delivered: usize,
    accepted: usize,
}

struct PackLead {
    claim: blaze_dist_local::protocol::Claim,
    claimed: blaze_dist_local::protocol::Claimed,
}

impl PackLead {
    fn heartbeats(&self, at_ms: u64, transactions: &[common::Transaction]) -> HeartbeatObservation {
        let mut observed = HeartbeatObservation { at_ms, produced: 0, delivered: 0, accepted: 0 };
        for transaction in transactions {
            let ClientFrame::Request(request) = &transaction.request else { continue };
            let Command::WorkerEvents(events) = &request.command else { continue };
            if transaction.at_ms != at_ms
                || events.content != self.claim.content
                || events.request.execution != self.claim.execution
                || events.request.attempt != self.claimed.attempt
                || Some(&events.executor) != self.claimed.executor.as_ref()
                || !events.request.events.is_empty()
            {
                continue;
            }
            observed.produced += 1;
            observed.delivered += usize::from(transaction.delivered);
            if let Some(ServerFrame::Response(response)) = &transaction.response
                && matches!(&response.answer, Answer::WorkerEvents(answer) if answer.verdict == 0)
            {
                assert!(transaction.delivered, "a suppressed heartbeat cannot have a reply");
                observed.accepted += 1;
            }
        }
        observed
    }
}

/// Physical supervision observes actual byte exchanges; it never moves protocol time.
struct Observe<'a> {
    world: &'a World,
    until_ns: u64,
}

impl<'a> Observe<'a> {
    fn new(world: &'a World, bound: Duration) -> Self {
        let until_ns = SystemClock.monotonic_nanos().unwrap()
            .saturating_add(u64::try_from(bound.as_nanos()).unwrap());
        Self { world, until_ns }
    }

    fn until<T>(&self, what: &str, mut find: impl FnMut(&[common::Transaction]) -> Option<T>) -> T {
        loop {
            let transactions = self.world.connector.transactions();
            assert!(
                SystemClock.monotonic_nanos().unwrap() < self.until_ns,
                "{what} did not arrive within its physical bound: {transactions:?}"
            );
            if let Some(found) = find(&transactions) {
                return found;
            }
            // Only a reached transcript establishes ordering. This bounded yield lets
            // the real agent/HTTP threads run without impersonating a protocol tick.
            sleep(Duration::from_millis(1));
        }
    }
}

struct CancelAgent<'a>(&'a AtomicBool);

impl Drop for CancelAgent<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn held_phase_pack(delivery: HeartbeatDelivery) {
    let world = world(1, WorkConfig::default());
    let alloc = world.alloc;
    let listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let defaults = ExecutionConfig::default();
    assert_eq!(defaults.heartbeat_ms * defaults.missed_heartbeats, 15_000);
    let unit = unit(44, 2, alloc);
    let mut compiler = Compiler {
        names: unit.names.clone(),
        log: Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc),
        who: 0,
        entered: Arc::new_in(AtomicUsize::new(0), alloc),
        wait_for: 1,
        alloc,
    };
    let mut cfg = config(&world, &world.blobs);
    cfg.blobs.address = listener.local_addr();
    let cancelled = AtomicBool::new(false);
    let (held, wait_held) = channel(alloc);
    let (release, released) = channel(alloc);
    let (stop, stopped) = channel(alloc);
    let proxy = PhasePackProxy {
        listener: &listener, origin: &world.blobs, held,
        release: &released, stop: &stopped,
    };
    let mut observer = world.client();
    let result = scope(alloc, |s| {
        let proxy_thread = s.spawn(move || proxy.run()).unwrap();
        let running = match s.spawn(|| agent::run(&cfg, &unit, &mut compiler, &cancelled)) {
            Ok(running) => running,
            Err(why) => {
                let _ = stop.send(());
                panic!("agent thread: {why}");
            }
        };
        let cleanup = EndProxy { stop: &stop, release: &release };
        let cancel = CancelAgent(&cancelled);
        if let Err(why) = wait_held.recv_timeout(Duration::from_secs(30)) {
            // Preserve the failing state before cancellation adds carrier traffic, and
            // release both workers before joining. Their cleanup results are evidence,
            // not necessarily the original reason the held request never arrived.
            let before_cleanup = world.connector.transactions();
            drop(cancel);
            drop(cleanup);
            let agent = running.join();
            let proxy = proxy_thread.join();
            panic!(
                "phase-pack GET was not reached: {why:?}; agent after cleanup: {agent:?}; \
                 proxy after cleanup: {proxy:?}; {} transactions before cleanup, latest: {:?}",
                before_cleanup.len(),
                &before_cleanup[before_cleanup.len().saturating_sub(16)..],
            );
        }
        assert_eq!(world.clock.current(), 0, "the GET must be held before protocol time moves");
        let observe = Observe::new(&world, Duration::from_secs(30));
        let lead = observe.until("the actual original lead", |transactions| {
            transactions.iter().find_map(|transaction| {
                let ClientFrame::Request(request) = &transaction.request else { return None };
                let Command::Claim(claim) = &request.command else { return None };
                let Some(ServerFrame::Response(response)) = &transaction.response else { return None };
                let Answer::Claimed(claimed) = &response.answer else { return None };
                (claimed.lead && claimed.executor.is_some()).then(|| PackLead {
                    claim: claim.clone(), claimed: claimed.clone(),
                })
            })
        });
        assert_eq!(lead.claimed.attempt, Attempt(1));
        let packs_request = blaze_dist_local::protocol::Packs {
            content: lead.claim.content, execution: lead.claim.execution,
        };
        let Answer::Packs(committed) = observer.call(Command::Packs(packs_request.clone())).unwrap()
        else { panic!("the held GET must import the actual committed phase") };
        let packs = committed.packs.unwrap();
        assert!(!packs.is_empty());
        let before_fault = world.connector.transactions().len();
        world.connector.suppress_worker_events(delivery == HeartbeatDelivery::Suppressed);
        let mut heartbeats = Vec::new_in(alloc);
        heartbeats.push(observe.until("a heartbeat after the selected delivery boundary", |transactions| {
            let heartbeat = lead.heartbeats(0, transactions.get(before_fault..).unwrap());
            let reached = match delivery {
                HeartbeatDelivery::Live => heartbeat.accepted > 0,
                // A final live request may precede the fault's lock acquisition.
                // Both are at time zero; require the actual withheld attempt too.
                HeartbeatDelivery::Suppressed => heartbeat.produced > heartbeat.delivered,
            };
            reached.then_some(heartbeat)
        }));
        for at_ms in [5_000, 10_000, 15_000, 15_500] {
            world.connector.advance(at_ms).unwrap();
            let observed = if delivery == HeartbeatDelivery::Live {
                observe.until("an accepted heartbeat at the stepped clock", |transactions| {
                    let heartbeat = lead.heartbeats(at_ms, transactions);
                    (heartbeat.accepted > 0).then_some(heartbeat)
                })
            } else {
                lead.heartbeats(at_ms, &world.connector.transactions())
            };
            assert_eq!(observed.at_ms, at_ms);
            if delivery == HeartbeatDelivery::Live {
                assert!(observed.produced >= observed.delivered && observed.delivered >= observed.accepted);
            } else {
                assert_eq!(observed.accepted, 0, "suppression renewed the lead: {observed:?}");
                assert_eq!(observed.delivered, 0, "suppression delivered bytes: {observed:?}");
            }
            heartbeats.push(observed);
        }
        assert!(world.clock.current() > defaults.heartbeat_ms * defaults.missed_heartbeats);
        let effects = world.effects.lock();
        let lost = effects.iter().any(|(_, execution, effect)| {
            *execution == lead.claim.execution && matches!(effect, JobEffect::NeedLead)
        });
        assert_eq!(lost, delivery == HeartbeatDelivery::Suppressed, "{heartbeats:?}; {effects:?}");
        if delivery == HeartbeatDelivery::Suppressed {
            assert!(effects.iter().any(|(_, execution, effect)| {
                *execution == lead.claim.execution && matches!(effect,
                    JobEffect::Kill { executor, assignment }
                        if Some(executor) == lead.claimed.executor.as_ref()
                            && assignment.attempt == lead.claimed.attempt
                )
            }), "the real expired assignment must be stopped: {effects:?}");
        }
        drop(effects);
        if delivery == HeartbeatDelivery::Suppressed {
            let refused = observer.call(Command::CommitPublication(
                blaze_dist_local::protocol::CommitPublication {
                    content: lead.claim.content, execution: lead.claim.execution,
                    attempt: lead.claimed.attempt, executor: lead.claimed.executor.unwrap(), packs,
                },
            )).unwrap();
            assert!(matches!(&refused, Answer::Error(why)
                if blaze_dist::Refusal::of(why) == Some(blaze_dist::Refusal::Ended)),
                "the expired lead's otherwise valid publication must be fenced: {refused:?}");
            let Answer::Publication(publication) = observer.call(Command::Publication(packs_request)).unwrap()
            else { panic!("the publication oracle was refused") };
            assert!(publication.packs.is_none() && publication.accepted_attempt.is_none());
        }
        release.send(()).unwrap();
        let result = running.join().unwrap();
        drop(cancel);
        drop(cleanup);
        proxy_thread.join().unwrap().unwrap();
        result
    });
    observer.release().unwrap();
    if delivery == HeartbeatDelivery::Live {
        let result = result.unwrap();
        assert_eq!(result.attempt, Some(1), "slow cache IO must not reassign a healthy lead");
        assert_eq!(result.publication_attempt, Some(1));
        assert_eq!(result.values.len(), 2);
    } else {
        assert!(result.is_err(), "a lead with suppressed renewals published its tail");
        assert!(world.blobs.published(&unit.spec, alloc).unwrap().is_none());
    }
}

#[test]
fn a_first_writer_accepts_equal_outputs_in_a_different_pack_partition() {
    // A holder may export verified neighboring values alongside a grant. Both pack
    // partitions below contain exactly the same logical values for the same unit.
    struct WithNeighbors(WireVec<Digest>, WireAlloc);
    impl Granted for WithNeighbors {
        type Error = Infallible;

        fn compile(&mut self, names: &[usize]) -> Result<Grant, Self::Error> {
            let alloc = self.1;
            let mut values = Vec::with_capacity_in(self.0.len(), alloc);
            for name in &self.0 {
                values.push(value_of(name, alloc));
            }
            let mut emissions = Vec::with_capacity_in(names.len(), alloc);
            for at in names {
                emissions.push(Emission::plain(self.0[*at]));
            }
            Ok(Grant {
                values,
                compiled: u64::try_from(names.len()).unwrap(),
                stored: 0,
                emissions,
            })
        }
    }
    let world = world(1, WorkConfig { grant_roots: 1, ..Default::default() });
    let alloc = world.alloc;
    let unit = unit(45, 2, alloc);
    let never = AtomicBool::new(false);
    let cfg = config(&world, &world.blobs);
    let first =
        agent::run(&cfg, &unit, &mut WithNeighbors(unit.names.clone(), alloc), &never).unwrap();
    assert_eq!(first.packs.len(), 1);
    let old = world.blobs.published(&unit.spec, alloc).unwrap().unwrap();
    let mut split = Vec::new_in(alloc);
    for name in &unit.names {
        let mut vals = Vec::new_in(alloc);
        vals.push(value_of(name, alloc));
        let pack = Pack::of(vals, alloc).unwrap();
        world.blobs.put_pack(&pack, alloc).unwrap();
        split.push(pack.reference);
    }
    split.sort();
    let proposed = blaze_wire::pack_list::encode(&split, alloc);
    assert_ne!(proposed, old, "the first-writer check must compare actual different partitions");
    world.blobs.publish(&unit.spec, &proposed, alloc).unwrap();
    assert_eq!(
        world.blobs.published(&unit.spec, alloc).unwrap().unwrap(),
        old,
        "the first writer remains immutable"
    );
    assert_eq!(agent::import(&world.blobs, &split, alloc).unwrap(), first.values);

    // Same key sets cannot hide a different value or kind behind a different partition.
    for kind in [1, 2] {
        let mut values = Vec::with_capacity_in(unit.names.len(), alloc);
        for name in &unit.names {
            values.push(value_of(name, alloc));
        }
        values[0].kind = kind;
        if kind == 1 {
            values[0].bytes.push(99);
        }
        let wrong = Pack::of(values, alloc).unwrap();
        world.blobs.put_pack(&wrong, alloc).unwrap();
        let refused = world
            .blobs
            .publish(&unit.spec, &blaze_wire::pack_list::encode(&[wrong.reference], alloc), alloc)
            .unwrap_err();
        assert!(matches!(
            agent::decide(&LocalPolicy::Fallback, refused, alloc),
            Err(Error::Committed(_))
        ));
    }
    let mut cold = cfg;
    cold.socket = world.dir.join("no-coordinator.sock");
    let restored = agent::run(&cold, &unit, &mut Vanishes(alloc), &never).unwrap();
    assert_eq!(restored.source, Source::Published);
    assert_eq!(restored.values, first.values);
}

#[test]
fn an_already_cancelled_build_never_submits_an_execution() {
    let world = world(0, WorkConfig::default());
    let alloc = world.alloc;
    let unit = unit(5, 2, alloc);
    let config = config(&world, &world.blobs);
    let job = |unit: Digest| blaze_wire::JobRequest {
        unit,
        platform: config.platform,
        namespace: Namespace::Main,
        source: [0; 32],
        deadline_ms: 1_000_000,
        local: LocalPolicy::Never,
    };
    let mut client = world.client();
    let mut execution_of = |unit: Digest| {
        let Answer::Binding(binding) =
            client.call(Command::Submit(submission(&job(unit), NEED, alloc))).unwrap()
        else {
            panic!("the unit was refused");
        };
        binding.subscription.execution.0
    };
    // Executions are numbered in order. No executor runs them, so one that stays stays running.
    let before = execution_of([200; 32]);
    let cancelled = AtomicBool::new(true);
    let error = agent::run(&config, &unit, &mut Vanishes(alloc), &cancelled).unwrap_err();
    let rendered = format_in!(alloc, "{error}");
    assert!(rendered.contains("cancelled"), "{error}");
    assert!(matches!(agent::decide(&LocalPolicy::Fallback, error, alloc), Err(Error::Cancelled(_))));
    // Cancellation is checked before cache access or submission, so there is no intervening job.
    assert_eq!(execution_of(unit.spec), before + 1);
}

/// A compiler gate establishes which work is still running when cancellation occurs.
struct Holding {
    names: WireVec<Digest>,
    entered: Option<Sender<()>>,
    release: Option<Receiver<()>>,
    alloc: WireAlloc,
}

impl Granted for Holding {
    type Error = Infallible;

    fn compile(&mut self, names: &[usize]) -> Result<Grant, Self::Error> {
        let alloc = self.alloc;
        if let Some(entered) = self.entered.take() {
            entered.send(()).unwrap();
            self.release.take().unwrap().recv_timeout(AGENT_LIMIT).expect("test releases the held compiler");
        }
        let mut values = Vec::with_capacity_in(names.len(), alloc);
        let mut emissions = Vec::with_capacity_in(names.len(), alloc);
        for at in names {
            values.push(value_of(&self.names[*at], alloc));
            emissions.push(Emission::plain(self.names[*at]));
        }
        Ok(Grant {
            values,
            compiled: u64::try_from(names.len()).unwrap(),
            stored: 0,
            emissions,
        })
    }
}

fn hold_first(unit: &Unit, alloc: WireAlloc) -> (Holding, Receiver<()>, Sender<()>) {
    let (entered, waiting) = channel(alloc);
    let (release, gate) = channel(alloc);
    (
        Holding { names: unit.names.clone(), entered: Some(entered), release: Some(gate), alloc },
        waiting,
        release,
    )
}

fn observer_subscribes(
    observer: &mut Client<DrivenConnector>,
    unit: &Unit,
    alloc: WireAlloc,
) -> blaze_dist_local::protocol::Binding {
    let request = blaze_wire::JobRequest {
        unit: unit.spec,
        platform: agent::platform(TRIPLE),
        namespace: Namespace::Main,
        source: [0; 32],
        deadline_ms: observer.welcome.now_ms + 120_000,
        local: LocalPolicy::Never,
    };
    let Answer::Binding(binding) =
        observer.call(Command::Submit(submission(&request, NEED, alloc))).unwrap()
    else {
        panic!("the observer's subscription was refused")
    };
    binding
}

#[test]
fn a_cancelled_helper_releases_its_slot_only_after_its_compiler_stops() {
    let world = world(2, WorkConfig { grant_roots: 1, ..Default::default() });
    let alloc = world.alloc;
    let original = unit(94, 6, alloc);
    let next = unit(95, 1, alloc);
    let (mut lead, lead_waiting, release_lead) = hold_first(&original, alloc);
    let (mut helper, helper_waiting, release_helper) = hold_first(&original, alloc);
    let (mut next_compiler, next_waiting, release_next) = hold_first(&next, alloc);
    let cancelled = AtomicBool::new(false);
    let never = AtomicBool::new(false);
    let mut observer = world.client();
    let surviving = observer_subscribes(&mut observer, &original, alloc);
    scope(alloc, |s| {
        let (world, original, next) = (&world, &original, &next);
        let (never, cancelled) = (&never, &cancelled);
        // Release all gates on an assertion failure before scope joins the workers.
        let _gates = (ReleaseCompiler(&release_lead), ReleaseCompiler(&release_helper), ReleaseCompiler(&release_next));
        let _cancel = CancelAgent(cancelled);
        let leading = s
            .spawn(move || {
                agent::run(&config(world, &world.blobs), original, &mut lead, never)
                    .unwrap()
            })
            .unwrap();
        lead_waiting.recv_timeout(AGENT_LIMIT).expect("lead entered the first compile callback");
        let helping = s
            .spawn(move || {
                agent::run(
                    &config(world, &world.blobs),
                    original,
                    &mut helper,
                    cancelled,
                )
            })
            .unwrap();
        helper_waiting.recv_timeout(AGENT_LIMIT).expect("helper entered before cancellation");
        cancelled.store(true, Ordering::Release);
        let queued = observer_subscribes(&mut observer, next, alloc);
        let Answer::Claimed(claim) = observer
            .call(Command::Claim(blaze_dist_local::protocol::Claim {
                content: queued.subscription.content,
                execution: queued.subscription.execution,
                claimant: [96; 32],
            }))
            .unwrap()
        else {
            panic!("the queued unit's claim was refused")
        };
        assert!(claim.executor.is_none(), "a compiler still running must retain its reservation");

        release_helper.send(()).unwrap();
        assert!(matches!(helping.join().unwrap(), Err(Error::Cancelled(_))));
        let Answer::Terminal(terminal) =
            observer.call(Command::Terminal(surviving.subscription.clone())).unwrap()
        else {
            panic!("the surviving subscriber's terminal lookup was refused")
        };
        assert!(terminal.value.is_none(), "the helper's cancellation must leave its lead running");
        let running_next = s
            .spawn(move || {
                agent::run(
                    &config(world, &world.blobs),
                    next,
                    &mut next_compiler,
                    never,
                )
            })
            .unwrap();
        // The lead remains held until the next compiler actually enters. Its entry proves
        // that helper retirement and the exact ACK made the second builder available.
        let entered = next_waiting.recv_timeout(AGENT_LIMIT);
        // Release both gates before reporting a failed observation, so unwinding cannot
        // strand a compiler behind this test's own gate.
        let lead_released = release_lead.send(());
        let next_released = release_next.send(());
        entered.expect("the next compiler enters while the original lead is still held");
        lead_released.unwrap();
        next_released.unwrap();
        let completed = running_next.join().unwrap().unwrap();
        assert_eq!(completed.execution, Some(queued.subscription.execution.0));
        assert_eq!(completed.values.len(), next.names.len());
        let completed = leading.join().unwrap();
        assert_eq!(completed.execution, Some(surviving.subscription.execution.0));
        assert_eq!(completed.values.len(), original.names.len());
    });
    observer.release().unwrap();
}

#[test]
fn cancellation_before_observing_promotion_retires_the_owned_current_slot() {
    let world = world(2, WorkConfig { grant_roots: 1, ..Default::default() });
    let alloc = world.alloc;
    let original = unit(97, 6, alloc);
    let occupied = unit(98, 1, alloc);
    let next = unit(99, 0, alloc);
    let (mut lead, lead_waiting, release_lead) = hold_first(&original, alloc);
    let (mut helper, helper_waiting, release_helper) = hold_first(&original, alloc);
    let (mut occupying, occupied_waiting, release_occupied) = hold_first(&occupied, alloc);
    let cancel_lead = AtomicBool::new(false);
    let cancel_helper = AtomicBool::new(false);
    let never = AtomicBool::new(false);
    let mut observer = world.client();
    let surviving = observer_subscribes(&mut observer, &original, alloc);
    scope(alloc, |s| {
        let (world, original, occupied) = (&world, &original, &occupied);
        let (cancel_lead, cancel_helper, never) = (&cancel_lead, &cancel_helper, &never);
        let _gates = (ReleaseCompiler(&release_lead), ReleaseCompiler(&release_helper), ReleaseCompiler(&release_occupied));
        let _cancel = (CancelAgent(cancel_lead), CancelAgent(cancel_helper));
        let leading = s
            .spawn(move || {
                agent::run(
                    &config(world, &world.blobs),
                    original,
                    &mut lead,
                    cancel_lead,
                )
            })
            .unwrap();
        lead_waiting.recv_timeout(AGENT_LIMIT).expect("lead entered before promotion");
        let helping = s
            .spawn(move || {
                agent::run(
                    &config(world, &world.blobs),
                    original,
                    &mut helper,
                    cancel_helper,
                )
            })
            .unwrap();
        helper_waiting.recv_timeout(AGENT_LIMIT).expect("helper entered before promotion");

        cancel_lead.store(true, Ordering::Release);
        release_lead.send(()).unwrap();
        assert!(matches!(leading.join().unwrap(), Err(Error::Cancelled(_))));
        let Answer::Binding(promoted) =
            observer.call(Command::Resume(surviving.subscription.clone())).unwrap()
        else {
            panic!("the survivor could not observe the helper's promotion")
        };
        assert!(promoted.attempt > surviving.attempt);
        // This helper is still inside its original compile callback. It cannot yet
        // have returned to the agent loop and observed or claimed the new attempt.
        cancel_helper.store(true, Ordering::Release);
        let holding = s
            .spawn(move || {
                agent::run(
                    &config(world, &world.blobs),
                    occupied,
                    &mut occupying,
                    never,
                )
                .unwrap()
            })
            .unwrap();
        occupied_waiting.recv_timeout(AGENT_LIMIT).expect("the other compiler occupied its slot");
        let queued = observer_subscribes(&mut observer, &next, alloc);
        let Answer::Claimed(claim) = observer
            .call(Command::Claim(blaze_dist_local::protocol::Claim {
                content: queued.subscription.content,
                execution: queued.subscription.execution,
                claimant: [100; 32],
            }))
            .unwrap()
        else {
            panic!("the next unit's claim was refused")
        };
        assert!(claim.executor.is_none(), "both local compilers still hold their slots");

        release_helper.send(()).unwrap();
        assert!(matches!(helping.join().unwrap(), Err(Error::Cancelled(_))));
        let Answer::Terminal(terminal) =
            observer.call(Command::Terminal(surviving.subscription.clone())).unwrap()
        else {
            panic!("the survivor's terminal lookup was refused")
        };
        assert_eq!(
            terminal.value.unwrap().termination.outcome,
            blaze_wire::Outcome::Lost,
            "retiring the second lead preserves the existing reassignment bound"
        );
        let mut next_config = config(world, &world.blobs);
        next_config.deadline = Duration::from_secs(2);
        let completed = agent::run(&next_config, &next, &mut Vanishes(alloc), never).unwrap();
        assert_eq!(completed.execution, Some(queued.subscription.execution.0));
        // The first slot is occupied by another unit. The next unit can run only if
        // cleanup discovered and acknowledged the helper's unobserved current token.
        release_occupied.send(()).unwrap();
        assert_eq!(holding.join().unwrap().values.len(), occupied.names.len());
    });
    observer.release().unwrap();
}

#[test]
fn an_execution_that_ended_says_why_and_the_requester_goes_by_its_policy() {
    // No builder ever runs the job: the subscriber's own deadline ends it `TimedOut`, which is
    // no verdict, so `Fallback` compiles here and `Never` stops the build.
    let world = world(0, WorkConfig::default());
    let alloc = world.alloc;
    let unit = unit(6, 2, alloc);
    let cancelled = AtomicBool::new(false);
    let config = config(&world, &world.blobs);
    let mut observer = world.client();
    // This is a protocol-deadline test. The ordinary 120-second real operation
    // guard stays in force; a 50-millisecond physical race does not establish it.
    let failure = scope(alloc, |s| {
        let running = s.spawn(|| agent::run(&config, &unit, &mut Vanishes(alloc), &cancelled)).unwrap();
        let cancel = CancelAgent(&cancelled);
        let observe = Observe::new(&world, Duration::from_secs(20));
        let submitted = observe.until("the agent's actual pending submission", |transactions| {
            transactions.iter().find_map(|transaction| {
                let ClientFrame::Request(request) = &transaction.request else { return None };
                let Command::Submit(submit) = &request.command else { return None };
                let Some(ServerFrame::Response(response)) = &transaction.response else { return None };
                let Answer::Binding(binding) = &response.answer else { return None };
                let request: blaze_wire::JobRequest = blaze_wire::decode(
                    &submit.request.bytes, &blaze_wire::Limits::DOCUMENTED, alloc,
                ).unwrap();
                assert_eq!(request.unit, unit.spec);
                Some(SubmittedDeadline { deadline_ms: request.deadline_ms, binding: binding.clone() })
            })
        });
        assert!(submitted.deadline_ms > world.clock.current());
        world.connector.advance(submitted.deadline_ms.checked_sub(1).unwrap()).unwrap();
        let Answer::Terminal(pending) = observer.call(Command::Terminal(submitted.binding.subscription.clone())).unwrap()
        else { panic!("the original subscription's pending lookup was refused") };
        assert_eq!(pending.subscription, submitted.binding.subscription);
        assert!(pending.value.is_none(), "the subscriber ended before its own deadline");
        world.connector.advance(submitted.deadline_ms.checked_add(1).unwrap()).unwrap();
        let Answer::Terminal(ended) = observer.call(Command::Terminal(submitted.binding.subscription.clone())).unwrap()
        else { panic!("the original subscription's expired lookup was refused") };
        assert_eq!(ended.subscription, submitted.binding.subscription);
        assert_eq!(ended.value.unwrap().termination.outcome, blaze_wire::Outcome::TimedOut);
        let failure = running.join().unwrap().unwrap_err();
        drop(cancel);
        failure
    });
    observer.release().unwrap();
    let Error::Ended(termination) = &failure else { panic!("{failure}") };
    assert_eq!(termination.outcome, blaze_wire::Outcome::TimedOut);
    assert!(
        agent::decide(&LocalPolicy::Fallback, Error::Ended(termination.clone()), alloc).is_ok()
    );
    assert!(agent::decide(&LocalPolicy::Never, failure, alloc).is_err());
}

struct SubmittedDeadline {
    deadline_ms: u64,
    binding: blaze_dist_local::protocol::Binding,
}

#[test]
fn a_verdict_is_taken_under_every_policy() {
    use blaze_wire::job_terminal_v2::{TerminationReasonV2, TerminationV2, VERSION};
    let alloc = test_alloc();
    let reported = TerminationV2 {
        version: VERSION,
        outcome: blaze_wire::Outcome::Failed,
        reason: TerminationReasonV2::Reported,
    };
    for policy in [LocalPolicy::Never, LocalPolicy::Fallback] {
        assert!(agent::decide(&policy, Error::Ended(reported.clone()), alloc).is_err());
    }
}

#[test]
fn a_final_compiler_or_output_refusal_cannot_fall_back() {
    struct Refuses {
        malformed_output: bool,
        succeeds: bool,
        calls: usize,
        alloc: WireAlloc,
    }
    impl Granted for Refuses {
        type Error = TestError;

        fn compile(&mut self, _: &[usize]) -> Result<Grant, Self::Error> {
            panic!("this fixture has no distributable roots")
        }

        fn complete(
            &mut self,
            _: &mut dyn Iterator<Item = ValueRef<'_>>,
            output: &mut dyn FnMut(Value),
        ) -> Result<(), Self::Error> {
            self.calls += 1;
            if self.succeeds {
                return Ok(());
            }
            let first = value_of(&[92; 32], self.alloc);
            output(first.clone());
            if !self.malformed_output {
                return Err(TestError(WireString::from_str_in(
                    "fixture::tail: output export refused conflicting immutable bytes",
                    self.alloc,
                )));
            }
            let mut second = first.clone();
            second.bytes.push(1);
            output(second);
            Ok(())
        }
    }

    for malformed_output in [false, true] {
        for policy in [LocalPolicy::Never, LocalPolicy::Fallback] {
            // The refusal comes from the real compiler callback. This test does not
            // advance protocol time; its existing physical operation guard is retained.
            let execution = ExecutionConfig {
                heartbeat_ms: 30_000,
                completion: CompletionMode::PublishedWork,
                ..Default::default()
            };
            let world = world_for_execution(&[Namespace::Main], execution, CarrierConfig::default());
            let alloc = world.alloc;
            let unit = unit(93, 0, alloc);
            let mut cfg = config(&world, &world.blobs);
            cfg.local = policy.clone();
            cfg.deadline = Duration::from_secs(45);
            let mut compiler = Refuses { malformed_output, succeeds: false, calls: 0, alloc };
            let mut observer = world.client();
            let request = blaze_wire::JobRequest {
                unit: unit.spec,
                platform: cfg.platform,
                namespace: cfg.namespace.clone(),
                source: cfg.source,
                deadline_ms: observer.welcome.now_ms + 120_000,
                local: policy.clone(),
            };
            let Answer::Binding(observing) =
                observer.call(Command::Submit(submission(&request, NEED, alloc))).unwrap()
            else {
                panic!("the observer's subscription was refused")
            };
            let failure =
                agent::run(&cfg, &unit, &mut compiler, &AtomicBool::new(false)).unwrap_err();
            let spec_hex = format_in!(alloc, "{}", blaze_wire::json::hex(&unit.spec));
            assert!(
                matches!(&failure, Error::Refused(why)
                    if why.contains(spec_hex.as_str())
                        && why.contains(if malformed_output {
                            "full output cannot be packed"
                        } else {
                            "fixture::tail: output export refused conflicting immutable bytes"
                        })),
                "{failure}; observer terminal: {:?}",
                observer.call(Command::Terminal(observing.subscription.clone()))
            );
            assert!(matches!(agent::decide(&policy, failure, alloc), Err(Error::Refused(_))));
            assert_eq!(compiler.calls, 1);
            assert!(world.blobs.published(&unit.spec, alloc).unwrap().is_none());
            let mut emitted_vals = Vec::new_in(alloc);
            emitted_vals.push(value_of(&[92; 32], alloc));
            let emitted_before_refusal = Pack::of(emitted_vals, alloc).unwrap();
            assert!(
                world.blobs.pack(&emitted_before_refusal.reference.pack, alloc).unwrap().is_none(),
                "an emitted value cannot be uploaded before the compiler finishes successfully"
            );
            let Answer::Terminal(blaze_dist_local::protocol::Terminal {
                value: Some(terminal),
                ..
            }) = observer.call(Command::Terminal(observing.subscription)).unwrap()
            else {
                panic!("the lead's refusal must also end its other subscriber")
            };
            assert_eq!(terminal.termination.outcome, blaze_wire::Outcome::Failed);
            assert!(agent::decide(&policy, Error::Ended(terminal.termination), alloc).is_err());
            // Remove only the compiler/output fault. The same one-builder
            // coordinator must run this next execution: a refused tail's stop
            // acknowledgment cannot leave its reservation held forever.
            compiler.succeeds = true;
            let completed =
                agent::run(&cfg, &unit, &mut compiler, &AtomicBool::new(false)).unwrap();
            assert_eq!(completed.source, Source::Executed);
            assert_eq!(compiler.calls, 2);
            observer.release().unwrap();
        }
    }
}

#[test]
fn a_coordinator_that_is_gone_stops_the_build_unless_it_may_compile_here() {
    let world = world(1, WorkConfig::default());
    let alloc = world.alloc;
    let unit = unit(7, 2, alloc);
    let never = AtomicBool::new(false);
    world.connector.shutdown();
    let failure = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut Vanishes(alloc),
        &never,
    )
    .unwrap_err();
    assert!(matches!(failure, Error::Io(_)), "{failure}");
    assert!(agent::decide(&LocalPolicy::Fallback, failure, alloc).is_ok());
    let failure = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut Vanishes(alloc),
        &never,
    )
    .unwrap_err();
    assert!(agent::decide(&LocalPolicy::Never, failure, alloc).is_err());
}

/// A pull request's unit and the main line's run apart, and what either published is the other's.
#[test]
fn a_unit_published_by_one_pull_request_is_taken_by_another() {
    let world = world_with(
        &[Namespace::Pr(PrNamespace { n: 1 }), Namespace::Pr(PrNamespace { n: 2 })],
        WorkConfig::default(),
        CarrierConfig::default(),
    );
    let alloc = world.alloc;
    let unit = unit(8, 3, alloc);
    let never = AtomicBool::new(false);
    let log = Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc);
    let mut compiler = Compiler {
        names: unit.names.clone(),
        log,
        who: 0,
        entered: Arc::new_in(AtomicUsize::new(0), alloc),
        wait_for: 1,
        alloc,
    };
    let of_pr = |n: u64, source: u8| {
        let mut config = config(&world, &world.blobs);
        config.namespace = Namespace::Pr(blaze_wire::PrNamespace { n });
        config.source = [source; 32];
        config
    };
    let first = agent::run(&of_pr(1, 1), &unit, &mut compiler, &never).unwrap();
    assert_eq!(first.source, Source::Executed);
    assert_eq!(first.compiled_here, 3);
    let second = agent::run(&of_pr(2, 9), &unit, &mut compiler, &never).unwrap();
    assert_eq!(second.source, Source::Published, "another pull request schedules nothing");
    assert_eq!(second.compiled_here, 0);
    assert_eq!(second.values.len(), 3);
}

/// A unit of more functions than the carrier's own default allows is one a coordinator with the
/// bounds of a build (`blaze-dist-local coordinate`) runs; with the defaults its join waits.
#[test]
fn a_unit_of_many_functions_is_run_under_a_builds_bounds() {
    let carrier =
        CarrierConfig { max_roots: 1 << 24, max_grants: 1 << 20, ..CarrierConfig::default() };
    let world = world_with(
        &[Namespace::Main],
        WorkConfig { grant_roots: 1024, ..Default::default() },
        carrier,
    );
    let alloc = world.alloc;
    let mut names = Vec::with_capacity_in(5_000, alloc);
    for at in 0..5_000u32 {
        let mut it = [0u8; 32];
        it[..4].copy_from_slice(&at.to_be_bytes());
        it[4] = 0x5a;
        names.push(it);
    }
    let unit = Unit { spec: [33; 32], names: names.clone() };
    let never = AtomicBool::new(false);
    let mut compiler = Compiler {
        names,
        log: Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc),
        who: 0,
        entered: Arc::new_in(AtomicUsize::new(0), alloc),
        wait_for: 1,
        alloc,
    };
    let arrived = agent::run(
        &config(&world, &world.blobs),
        &unit,
        &mut compiler,
        &never,
    )
    .unwrap();
    assert_eq!(arrived.values.len(), 5_000);
    assert_eq!(arrived.compiled_here, 5_000);
}

/// An agent and its holder ask again and again in one session each, a grant of one name at a
/// time here: every answer but the last is let go, so no number of asks fills a session.
#[test]
fn an_agent_that_waits_asks_in_one_session_however_often() {
    let carrier = CarrierConfig { max_sessions: 4, ..CarrierConfig::default() };
    let world = world_with(
        &[Namespace::Main],
        WorkConfig { grant_roots: 1, ..Default::default() },
        carrier,
    );
    let alloc = world.alloc;
    let unit = unit(34, 12, alloc);
    let cancelled = AtomicBool::new(false);
    let (mut compiler, waiting, release) = hold_first(&unit, alloc);
    let cfg = config(&world, &world.blobs);
    let arrived = scope(alloc, |s| {
        let running = s.spawn(|| agent::run(&cfg, &unit, &mut compiler, &cancelled)).unwrap();
        let release_guard = ReleaseCompiler(&release);
        let cancel = CancelAgent(&cancelled);
        waiting.recv_timeout(AGENT_LIMIT).expect("compiler entered before repeated polls");
        let before_polls = world.connector.transactions().len();
        let observe = Observe::new(&world, AGENT_LIMIT);
        let polled = observe.until("multiple pending polls on one live session", |transactions| {
            let mut sessions = BTreeMap::new_in(alloc);
            for transaction in transactions.get(before_polls..).unwrap() {
                let ClientFrame::Request(request) = &transaction.request else { continue };
                if !matches!(&request.command, Command::Packs(_)) || !transaction.delivered {
                    continue;
                }
                let Some(ServerFrame::Response(response)) = &transaction.response else { continue };
                if matches!(&response.answer, Answer::Packs(packs) if packs.packs.is_none()) {
                    sessions.entry(request.session).or_insert_with(|| BTreeSet::new_in(alloc))
                        .insert(request.sequence);
                }
            }
            sessions.into_iter().find_map(|(session, sequences)| {
                (sequences.len() >= 2).then_some(PollingSession { session, requests: sequences.len() })
            })
        });
        assert!(polled.requests >= 2, "{polled:?}");
        assert!(world.connector.transactions().iter().any(|transaction| {
            matches!(&transaction.response, Some(ServerFrame::Welcome(welcome)) if welcome.session == polled.session)
        }), "the repeated polls must use an actually negotiated session: {polled:?}");
        release.send(()).unwrap();
        let arrived = running.join().unwrap().unwrap();
        drop(cancel);
        drop(release_guard);
        arrived
    });
    assert_eq!(arrived.values.len(), 12);
    assert_eq!(arrived.compiled_here, 12);
    assert_eq!(arrived.grants, 12, "the original one-root grant bound remains active");
}

#[derive(Debug)]
struct PollingSession {
    session: Digest,
    requests: usize,
}

struct ReleaseCompiler<'a>(&'a Sender<()>);

impl Drop for ReleaseCompiler<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// A warm local tail hit still belongs to the manifest sent to an empty subscriber.
struct WithTail<'a> {
    compiler: &'a mut Compiler,
    extra: Value,
}

impl Granted for WithTail<'_> {
    type Error = Infallible;

    fn compile(&mut self, names: &[usize]) -> Result<Grant, Self::Error> {
        self.compiler.compile(names)
    }

    fn complete(
        &mut self,
        _: &mut dyn Iterator<Item = ValueRef<'_>>,
        output: &mut dyn FnMut(Value),
    ) -> Result<(), Self::Error> {
        output(self.extra.clone());
        Ok(())
    }
}

/// The full manifest may repeat a committed value, but cannot accept a different value
/// under its immutable key. Refusal precedes both the tail upload and publication.
#[test]
fn a_tail_conflicting_with_committed_values_is_refused_before_publication() {
    for policy in [LocalPolicy::Never, LocalPolicy::Fallback] {
        for change in ["none", "bytes", "kind"] {
            let world = world(1, WorkConfig::default());
            let alloc = world.alloc;
            let unit = unit(94, 1, alloc);
            let original = value_of(&unit.names[0], alloc);
            let mut orig_vals = Vec::new_in(alloc);
            orig_vals.push(original.clone());
            let committed = Pack::of(orig_vals, alloc).unwrap();
            let mut extra = original.clone();
            match change {
                "bytes" => extra.bytes[0] ^= 1,
                "kind" => extra.kind += 1,
                "none" => {}
                _ => unreachable!(),
            }
            let mut extra_vals = Vec::new_in(alloc);
            extra_vals.push(extra.clone());
            let emitted = Pack::of(extra_vals, alloc).unwrap();
            let mut cfg = config(&world, &world.blobs);
            cfg.local = policy.clone();
            let log = Arc::new_in(Mutex::new(BTreeMap::new_in(alloc)), alloc);
            let mut compiler = Compiler {
                names: unit.names.clone(),
                log: log.clone(),
                who: 0,
                entered: Arc::new_in(AtomicUsize::new(0), alloc),
                wait_for: 1,
                alloc,
            };
            // Keep a subscription so the accepted publication and terminal can be
            // inspected after the agent has released its own session.
            let mut observer = world.client();
            let request = blaze_wire::JobRequest {
                unit: unit.spec,
                platform: cfg.platform,
                namespace: cfg.namespace.clone(),
                source: cfg.source,
                deadline_ms: observer.welcome.now_ms + 120_000,
                local: policy.clone(),
            };
            let Answer::Binding(observing) =
                observer.call(Command::Submit(submission(&request, NEED, alloc))).unwrap()
            else {
                panic!("the observer's subscription was refused")
            };
            let result = agent::run(
                &cfg,
                &unit,
                &mut WithTail { compiler: &mut compiler, extra },
                &AtomicBool::new(false),
            );
            assert_eq!(log.lock().len(), 1, "the compile phase must actually run");
            assert!(world.blobs.pack(&committed.reference.pack, alloc).unwrap().is_some());
            let Answer::Publication(publication) = observer
                .call(Command::Publication(blaze_dist_local::protocol::Packs {
                    content: observing.subscription.content,
                    execution: observing.subscription.execution,
                }))
                .unwrap()
            else {
                panic!("the observer must see the publication state")
            };
            if change == "none" {
                let arrived = result.unwrap();
                assert_eq!(arrived.source, Source::Executed);
                assert_eq!(arrived.values.len(), 1);
                assert_eq!(arrived.values[&original.key], (original.kind, original.bytes));
                assert_eq!(arrived.packs.as_slice(), &[committed.reference]);
                assert_eq!(publication.packs.as_deref(), Some(arrived.packs.as_slice()));
                assert!(publication.accepted_attempt.is_some());
                assert!(world.blobs.published(&unit.spec, alloc).unwrap().is_some());
            } else {
                let failure = result.unwrap_err();
                let key_hex = format_in!(alloc, "{}", blaze_wire::json::hex(&original.key));
                let spec_hex = format_in!(alloc, "{}", blaze_wire::json::hex(&unit.spec));
                assert!(
                    matches!(&failure, Error::Refused(why)
                        if why.contains("full output conflicts with the committed value")
                            && why.contains(key_hex.as_str())
                            && why.contains(spec_hex.as_str())),
                    "{change}: {failure}"
                );
                assert!(matches!(agent::decide(&policy, failure, alloc), Err(Error::Refused(_))));
                assert!(publication.packs.is_none(), "a conflicting full manifest was accepted");
                assert!(publication.accepted_attempt.is_none());
                assert!(world.blobs.published(&unit.spec, alloc).unwrap().is_none());
                assert!(
                    world.blobs.pack(&emitted.reference.pack, alloc).unwrap().is_none(),
                    "a conflicting tail must be refused before uploading any of its packs"
                );
            }
            let Answer::Terminal(blaze_dist_local::protocol::Terminal {
                value: Some(terminal),
                ..
            }) = observer.call(Command::Terminal(observing.subscription)).unwrap()
            else {
                panic!("the observer must receive the unit's final verdict")
            };
            assert_eq!(
                terminal.termination.outcome,
                if change == "none" {
                    blaze_wire::Outcome::Passed
                } else {
                    blaze_wire::Outcome::Failed
                }
            );
            observer.release().unwrap();
        }
    }
}

#[test]
fn a_late_subscriber_waits_for_the_one_leads_full_tail() {
    struct Paused<F> {
        during_tail: F,
        tails: Arc<AtomicUsize, WireAlloc>,
        extra: Value,
    }
    impl<F: FnMut()> Granted for Paused<F> {
        type Error = Infallible;

        fn compile(&mut self, _: &[usize]) -> Result<Grant, Self::Error> {
            panic!("empty work set")
        }
        fn complete(
            &mut self,
            _: &mut dyn Iterator<Item = ValueRef<'_>>,
            output: &mut dyn FnMut(Value),
        ) -> Result<(), Self::Error> {
            assert_eq!(self.tails.fetch_add(1, Ordering::SeqCst), 0);
            (self.during_tail)();
            output(self.extra.clone());
            Ok(())
        }
    }
    struct Reader;
    impl Granted for Reader {
        type Error = Infallible;

        fn compile(&mut self, _: &[usize]) -> Result<Grant, Self::Error> {
            panic!("late subscriber compiled")
        }
        fn complete(
            &mut self,
            _: &mut dyn Iterator<Item = ValueRef<'_>>,
            _: &mut dyn FnMut(Value),
        ) -> Result<(), Self::Error> {
            panic!("late subscriber ran a second tail")
        }
    }
    let world = world(2, WorkConfig::default());
    let alloc = world.alloc;
    let unit = Unit { spec: [82; 32], names: Vec::new_in(alloc) };
    let extra = value_of(&[83; 32], alloc);
    let tails = Arc::new_in(AtomicUsize::new(0), alloc);
    let never = AtomicBool::new(false);
    scope(alloc, |s| {
        let (world, unit, never) = (&world, &unit, &never);
        let mut joined = None;
        let mut reader = None;
        let first = {
            let mut compiler = Paused {
                // The tail owns this ordering; cold lead preparation cannot expire a
                // separate readiness wait before the late subscriber reaches it.
                during_tail: || {
                    let mut observer = world.client();
                    let request = blaze_wire::JobRequest {
                        unit: unit.spec,
                        platform: agent::platform(TRIPLE),
                        namespace: Namespace::Main,
                        source: [0; 32],
                        deadline_ms: observer.welcome.now_ms + 120_000,
                        local: LocalPolicy::Never,
                    };
                    let Answer::Binding(binding) =
                        observer.call(Command::Submit(submission(&request, NEED, alloc))).unwrap()
                    else {
                        panic!("the late subscriber must join the completing execution")
                    };
                    let Answer::Publication(publication) = observer
                        .call(Command::Publication(blaze_dist_local::protocol::Packs {
                            content: binding.subscription.content,
                            execution: binding.subscription.execution,
                        }))
                        .unwrap()
                    else {
                        panic!("the late subscriber must see the publication state")
                    };
                    assert!(publication.packs.is_none(), "the full tail is still held");
                    assert!(publication.accepted_attempt.is_none());
                    joined = Some((observer, binding));
                    reader = Some(s
                        .spawn(move || {
                            agent::run(&config(world, &world.blobs), unit, &mut Reader, never)
                                .unwrap()
                        })
                        .unwrap());
                },
                tails: tails.clone(),
                extra: extra.clone(),
            };
            agent::run(&config(world, &world.blobs), unit, &mut compiler, never).unwrap()
        };
        let (mut observer, joined) = joined.expect("the tail submitted a late subscriber");
        let second = reader.expect("the tail started a reader").join().unwrap();
        assert_eq!(first.execution, Some(joined.subscription.execution.0));
        assert_eq!(second.values, first.values);
        assert_eq!(second.values.get(&extra.key), Some(&(extra.kind, extra.bytes.clone())));
        assert_eq!(second.compiled_here, 0);
        assert_eq!(tails.load(Ordering::SeqCst), 1);
        let _ = observer.release();
    });
}

fn fixture_error(alloc: WireAlloc, action: &str, why: impl fmt::Debug) -> TestError {
    TestError(format_in!(alloc, "{action}: {why:?}"))
}

/// Holds one actual phase-pack GET while the controller exercises the coordinator.
/// The cache, TCP transfer, and physical bounds remain the real integration boundary.
struct PhasePackProxy<'a> {
    listener: &'a TcpListener,
    origin: &'a Blobs,
    // The producer owns the only sender, so an early proxy error disconnects the wait.
    held: Sender<()>,
    release: &'a Receiver<()>,
    stop: &'a Receiver<()>,
}

impl PhasePackProxy<'_> {
    fn run(&self) -> Result<(), TestError> {
        let alloc = self.origin.alloc;
        let clock = SystemClock;
        let until = clock.monotonic_nanos()
            .map_err(|why| fixture_error(alloc, "phase proxy clock", why))?
            .saturating_add(120_000_000_000);
        let mut held = false;
        let mut exchanges = 0;
        loop {
            if clock.monotonic_nanos().map_err(|why| fixture_error(alloc, "phase proxy clock", why))?
                >= until
            {
                return Err(TestError(WireString::from_str_in("phase proxy exchange deadline", alloc)));
            }
            let mut client = match self.listener.accept() {
                Ok(client) => client,
                Err(why) if why.is_would_block() => {
                    match self.stop.recv_timeout(Duration::from_millis(1)) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(RecvTimeoutError::Timeout) => continue,
                    }
                }
                Err(why) => return Err(fixture_error(alloc, "phase proxy accept", why)),
            };
            exchanges += 1;
            if exchanges > 64 {
                return Err(TestError(WireString::from_str_in("phase proxy exchange count", alloc)));
            }
            client.set_read_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "phase proxy read deadline", why))?;
            client.set_write_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "phase proxy write deadline", why))?;
            let request = proxy_request(&mut client, alloc)?;
            if !held && request.starts_with(b"GET /v1/blob/packs/") {
                held = true;
                self.held.send(()).map_err(|why| fixture_error(alloc, "phase GET reached", why))?;
                self.release.recv_timeout(Duration::from_secs(30))
                    .map_err(|why| fixture_error(alloc, "phase GET release", why))?;
            }
            let mut upstream = TcpStream::connect_timeout(self.origin.address, Duration::from_secs(30))
                .map_err(|why| fixture_error(alloc, "phase proxy upstream", why))?;
            upstream.set_read_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "phase upstream read deadline", why))?;
            upstream.set_write_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "phase upstream write deadline", why))?;
            upstream.write_all(&request)
                .map_err(|why| fixture_error(alloc, "phase proxy request", why))?;
            let mut relayed = 0usize;
            let mut buffer = [0u8; 8192];
            loop {
                let n = upstream.read(&mut buffer)
                    .map_err(|why| fixture_error(alloc, "phase proxy response", why))?;
                if n == 0 {
                    break;
                }
                relayed = relayed.saturating_add(n);
                if relayed > 1 << 20 {
                    return Err(TestError(WireString::from_str_in("phase proxy response size", alloc)));
                }
                client.write_all(buffer.get(..n).unwrap())
                    .map_err(|why| fixture_error(alloc, "phase relayed reply", why))?;
            }
        }
    }
}

struct RefusesCompilation<'a> {
    compiles: &'a AtomicUsize,
    tails: &'a AtomicUsize,
    alloc: WireAlloc,
}

impl Granted for RefusesCompilation<'_> {
    type Error = TestError;

    fn compile(&mut self, _: &[usize]) -> Result<Grant, Self::Error> {
        self.compiles.fetch_add(1, Ordering::SeqCst);
        Err(TestError(WireString::from_str_in("reader compiled an accepted unit", self.alloc)))
    }

    fn complete(
        &mut self,
        _: &mut dyn Iterator<Item = ValueRef<'_>>,
        _: &mut dyn FnMut(Value),
    ) -> Result<(), Self::Error> {
        self.tails.fetch_add(1, Ordering::SeqCst);
        Err(TestError(WireString::from_str_in("reader completed an accepted unit", self.alloc)))
    }
}

struct GatedTail {
    entered: Sender<()>,
    release: Receiver<()>,
    extra: Value,
    alloc: WireAlloc,
}

impl Granted for GatedTail {
    type Error = TestError;

    fn compile(&mut self, _: &[usize]) -> Result<Grant, Self::Error> {
        Err(TestError(WireString::from_str_in("the gated unit has no grant names", self.alloc)))
    }

    fn complete(
        &mut self,
        _: &mut dyn Iterator<Item = ValueRef<'_>>,
        output: &mut dyn FnMut(Value),
    ) -> Result<(), Self::Error> {
        self.entered.send(()).map_err(|why| fixture_error(self.alloc, "tail entered", why))?;
        self.release
            .recv_timeout(Duration::from_secs(20))
            .map_err(|why| fixture_error(self.alloc, "tail release", why))?;
        output(self.extra.clone());
        Ok(())
    }
}

/// Only the reader uses this proxy. The first real manifest miss is held across the
/// original lead's completion; subsequent requests use the unchanged real cache server.
struct StaleMissProxy<'a> {
    listener: &'a TcpListener,
    origin: &'a Blobs,
    missed: &'a Sender<()>,
    release: &'a Receiver<()>,
    stop: &'a Receiver<()>,
}

impl StaleMissProxy<'_> {
    fn run(&self) -> Result<(), TestError> {
        let alloc = self.origin.alloc;
        let clock = SystemClock;
        let until = clock.monotonic_nanos()
            .map_err(|why| fixture_error(alloc, "proxy clock", why))?
            .saturating_add(120_000_000_000);
        let mut exchanges = 0;
        loop {
            if clock.monotonic_nanos().map_err(|why| fixture_error(alloc, "proxy clock", why))?
                >= until
            {
                return Err(TestError(WireString::from_str_in("proxy exchange deadline", alloc)));
            }
            let mut client = match self.listener.accept() {
                Ok(client) => client,
                Err(why) if why.is_would_block() => {
                    // This wait observes shutdown; no timed delay establishes test ordering.
                    match self.stop.recv_timeout(Duration::from_millis(1)) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(RecvTimeoutError::Timeout) => continue,
                    }
                }
                Err(why) => return Err(fixture_error(alloc, "proxy accept", why)),
            };
            exchanges += 1;
            if exchanges > 64 {
                return Err(TestError(WireString::from_str_in("proxy exchange count", alloc)));
            }
            client.set_read_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "proxy read deadline", why))?;
            client.set_write_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "proxy write deadline", why))?;
            let request = proxy_request(&mut client, alloc)?;
            let mut upstream = TcpStream::connect_timeout(self.origin.address, Duration::from_secs(30))
                .map_err(|why| fixture_error(alloc, "proxy upstream", why))?;
            upstream.set_read_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "upstream read deadline", why))?;
            upstream.set_write_timeout(Some(Duration::from_secs(30)))
                .map_err(|why| fixture_error(alloc, "upstream write deadline", why))?;
            upstream.write_all(&request)
                .map_err(|why| fixture_error(alloc, "proxy request", why))?;
            let mut response = Vec::new_in(alloc);
            let mut buffer = [0u8; 4096];
            loop {
                let n = upstream.read(&mut buffer)
                    .map_err(|why| fixture_error(alloc, "proxy response", why))?;
                if n == 0 {
                    break;
                }
                if response.len().saturating_add(n) > 1 << 20 {
                    return Err(TestError(WireString::from_str_in("proxy response size", alloc)));
                }
                response.extend_from_slice(&buffer[..n]);
            }
            if exchanges == 1 {
                if !request.starts_with(b"GET /v1/list/manifests/")
                    || !response.starts_with(b"HTTP/1.1 404 ")
                {
                    return Err(TestError(WireString::from_str_in(
                        "proxy must capture a real initial manifest miss", alloc,
                    )));
                }
                self.missed.send(()).map_err(|why| fixture_error(alloc, "captured miss", why))?;
                self.release.recv_timeout(Duration::from_secs(20))
                    .map_err(|why| fixture_error(alloc, "stale miss release", why))?;
            }
            client.write_all(&response).map_err(|why| fixture_error(alloc, "relayed reply", why))?;
        }
    }
}

fn proxy_request(client: &mut TcpStream, alloc: WireAlloc) -> Result<WireVec<u8>, TestError> {
    let mut request = Vec::new_in(alloc);
    let mut buffer = [0u8; 4096];
    let end = loop {
        let n = client.read(&mut buffer).map_err(|why| fixture_error(alloc, "request head", why))?;
        if n == 0 || request.len().saturating_add(n) > 1 << 20 {
            return Err(TestError(WireString::from_str_in("proxy incomplete or oversized head", alloc)));
        }
        request.extend_from_slice(&buffer[..n]);
        if let Some(at) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let headers = core::str::from_utf8(&request[..end])
        .map_err(|why| fixture_error(alloc, "request head encoding", why))?;
    let length = headers.lines().filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>())
        .transpose().map_err(|why| fixture_error(alloc, "request body length", why))?
        .unwrap_or(0);
    let size = end.checked_add(length).filter(|size| *size <= 1 << 20)
        .ok_or_else(|| TestError(WireString::from_str_in("proxy request size", alloc)))?;
    while request.len() < size {
        let n = client.read(&mut buffer).map_err(|why| fixture_error(alloc, "request body", why))?;
        if n == 0 || request.len().saturating_add(n) > size {
            return Err(TestError(WireString::from_str_in("proxy incomplete or oversized body", alloc)));
        }
        request.extend_from_slice(&buffer[..n]);
    }
    Ok(request)
}

struct EndProxy<'a> {
    stop: &'a Sender<()>,
    release: &'a Sender<()>,
}

impl Drop for EndProxy<'_> {
    fn drop(&mut self) {
        let _ = self.release.send(());
        let _ = self.stop.send(());
    }
}

/// The HTTP miss and Unix admission use different transports. This real-socket control
/// holds the actual negative reply across durable completion, without a scheduling sleep.
/// It deliberately uses only the v5 public API so the old production adapter is a control.
#[test]
fn a_stale_cache_miss_after_publication_never_compiles_a_second_tail() {
    let world = world_from(WorldOptions {
        namespaces: &[Namespace::Main],
        execution: ExecutionConfig {
            completion: CompletionMode::PublishedWork,
            ..ExecutionConfig::default()
        },
        carrier: CarrierConfig::default(),
        workers: StartWorkers::OnClaim,
    });
    let alloc = world.alloc;
    let unit = unit(84, 0, alloc);
    let extra = value_of(&[85; 32], alloc);
    let never = AtomicBool::new(false);
    let compiles = AtomicUsize::new(0);
    let tails = AtomicUsize::new(0);
    let (entered, completing) = channel(alloc);
    let (release_lead, gate) = channel(alloc);
    let (missed, captured) = channel(alloc);
    let (release_miss, held) = channel(alloc);
    let (stop, stopped) = channel(alloc);
    let listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut reader_config = config(&world, &world.blobs);
    reader_config.blobs.address = listener.local_addr();
    let mut observer = world.client();
    let (first, second) = scope(alloc, |s| {
        let proxy = StaleMissProxy {
            listener: &listener, origin: &world.blobs, missed: &missed, release: &held, stop: &stopped,
        };
        let proxy = s.spawn(move || proxy.run()).unwrap();
        let end_proxy = EndProxy { stop: &stop, release: &release_miss };
        let lead_config = config(&world, &world.blobs);
        let unit = &unit;
        let never = &never;
        let mut compiler = GatedTail { entered, release: gate, extra: extra.clone(), alloc };
        let lead = s.spawn(move || agent::run(&lead_config, unit, &mut compiler, never)).unwrap();
        completing.recv_timeout(Duration::from_secs(20)).unwrap();
        let observing = observer_subscribes(&mut observer, unit, alloc);
        let mut reader = RefusesCompilation { compiles: &compiles, tails: &tails, alloc };
        let reader = s.spawn(move || agent::run(&reader_config, unit, &mut reader, never)).unwrap();
        captured.recv_timeout(Duration::from_secs(20)).unwrap();
        release_lead.send(()).unwrap();
        let first = lead.join().unwrap().unwrap();
        assert_eq!(first.execution, Some(observing.subscription.execution.0));
        let Answer::Terminal(terminal) = observer
            .call(Command::Terminal(observing.subscription)).unwrap()
        else {
            panic!("the completed lead lost its observer terminal")
        };
        assert_eq!(terminal.value.unwrap().termination.outcome, blaze_wire::Outcome::Passed);
        assert_eq!(
            world.blobs.published(&unit.spec, alloc).unwrap().unwrap(),
            blaze_wire::pack_list::encode(&first.packs, alloc),
        );
        release_miss.send(()).unwrap();
        let second = reader.join().unwrap();
        drop(end_proxy);
        proxy.join().unwrap().unwrap();
        (first, second)
    });
    assert_eq!(tails.load(Ordering::SeqCst), 0, "stale cache miss invoked Reader::complete");
    assert_eq!(compiles.load(Ordering::SeqCst), 0, "stale cache miss invoked Reader::compile");
    let second = second.unwrap();
    assert_eq!(second.values, first.values);
    assert_eq!(second.packs, first.packs);
    assert_eq!(second.values.get(&extra.key), Some(&(extra.kind, extra.bytes)));
    assert_eq!(second.compiled_here, 0);

    // The one builder cannot be reused until every owned assignment is stopped and acked.
    // A leaked reader interest/reservation would leave this unrelated unit unassigned.
    one_slot_is_reusable(&mut observer, alloc);
    observer.release().unwrap();
}

fn one_slot_is_reusable(observer: &mut Client<DrivenConnector>, alloc: WireAlloc) {
    let next = Unit { spec: [86; 32], names: Vec::new_in(alloc) };
    let queued = observer_subscribes(observer, &next, alloc);
    let Answer::Claimed(claim) = observer.call(Command::Claim(blaze_dist_local::protocol::Claim {
        content: queued.subscription.content,
        execution: queued.subscription.execution,
        claimant: [86; 32],
    })).unwrap() else {
        panic!("the publication reader prevented a new unit's claim")
    };
    let executor = claim.executor.expect("the publication reader leaked the only worker slot");
    let content = queued.subscription.content;
    let execution = queued.subscription.execution;
    assert!(matches!(observer.call(Command::Cancel(queued)).unwrap(), Answer::Ack(_)));
    assert!(matches!(observer.call(Command::KillAck(blaze_dist_local::protocol::KillAck {
        content, execution, executor, attempt: claim.attempt, alive: true,
    })).unwrap(), Answer::KillAck(blaze_dist_local::protocol::KillAnswer { accepted: true })));
}

enum AcceptedPack {
    Present,
    Missing,
}

fn accepted_before_mirror(pack_state: AcceptedPack) {
    let world = world_from(WorldOptions {
        namespaces: &[Namespace::Main],
        execution: ExecutionConfig {
            completion: CompletionMode::PublishedWork,
            ..ExecutionConfig::default()
        },
        carrier: CarrierConfig { max_subscribers: 1, ..CarrierConfig::default() },
        workers: StartWorkers::OnClaim,
    });
    let alloc = world.alloc;
    let unit = unit(87, 0, alloc);
    let extra = value_of(&[88; 32], alloc);
    let mut values = Vec::new_in(alloc);
    values.push(extra.clone());
    let pack = Pack::of(values, alloc).unwrap();
    world.blobs.put_pack(&pack, alloc).unwrap();
    let mut original = world.client();
    let binding = observer_subscribes(&mut original, &unit, alloc);
    let content = binding.subscription.content;
    let execution = binding.subscription.execution;
    let Answer::Claimed(claim) = original.call(Command::Claim(blaze_dist_local::protocol::Claim {
        content, execution, claimant: [87; 32],
    })).unwrap() else {
        panic!("the publication fixture could not own its lead")
    };
    assert!(matches!(claim.admission, blaze_dist_local::protocol::AdmissionState::Resolving(_)));
    let executor = claim.executor.unwrap();
    let attempt = claim.attempt;
    let resolved = original.call(Command::ResolvePublication(blaze_dist_local::protocol::ResolvePublication {
        content, execution, attempt, executor: executor.clone(), packs: None,
    })).unwrap();
    assert!(matches!(resolved, Answer::AdmissionState(blaze_dist_local::protocol::AdmissionState::Compile(_))));
    assert!(matches!(original.call(Command::Join(blaze_dist_local::protocol::Join {
        content,
        executor: executor.clone(),
        request: blaze_wire::WorkJoinRequest {
            execution, attempt, roots: agent::root_set(&unit, alloc),
            rejected: blaze_wire::Set::new(Vec::new_in(alloc)),
        },
    })).unwrap(), Answer::Join(_)));
    let accepted = original.call(Command::CommitPublication(blaze_dist_local::protocol::CommitPublication {
        content, execution, attempt, executor: executor.clone(),
        packs: Vec::from_slice_in(&[pack.reference.clone()], alloc),
    })).unwrap();
    assert!(matches!(accepted, Answer::Publication(blaze_dist_local::protocol::Publication {
        packs: Some(_), accepted_attempt: Some(_), ..
    })));
    assert!(world.blobs.published(&unit.spec, alloc).unwrap().is_none());
    assert!(matches!(original.call(Command::Cancel(binding.clone())).unwrap(), Answer::Ack(_)));
    let Answer::Terminal(cancelled) = original.call(Command::Terminal(binding.subscription.clone())).unwrap()
    else {
        panic!("the original subscriber lost its cancellation terminal")
    };
    assert_eq!(cancelled.value.as_ref().unwrap().termination.outcome, blaze_wire::Outcome::Cancelled);
    // This fixture executed no compiler. Its manually owned assignment is stopped now.
    assert!(matches!(original.call(Command::KillAck(blaze_dist_local::protocol::KillAck {
        content, execution, attempt, executor, alive: true,
    })).unwrap(), Answer::KillAck(blaze_dist_local::protocol::KillAnswer { accepted: true })));
    original.release().unwrap();

    let pack_hex = format_in!(alloc, "{}", blaze_wire::json::hex(&pack.reference.pack));
    if matches!(pack_state, AcceptedPack::Missing) {
        let relative = format_in!(alloc, "blobs/packs/{pack_hex}.pack");
        unlink_path(world.dir.join(relative.as_str()).as_str()).unwrap();
    }
    let compiles = AtomicUsize::new(0);
    let tails = AtomicUsize::new(0);
    let mut reader = RefusesCompilation { compiles: &compiles, tails: &tails, alloc };
    let cfg = config(&world, &world.blobs);
    let never = AtomicBool::new(false);
    let result = agent::run(&cfg, &unit, &mut reader, &never);
    assert_eq!(compiles.load(Ordering::SeqCst), 0, "accepted output invoked Reader::compile");
    assert_eq!(tails.load(Ordering::SeqCst), 0, "accepted output invoked Reader::complete");
    let arrived = match pack_state {
        AcceptedPack::Present => result.unwrap(),
        AcceptedPack::Missing => {
            let failure = result.unwrap_err();
            assert!(matches!(&failure, Error::Committed(why) if why.contains(pack_hex.as_str())), "{failure}");
            assert!(matches!(agent::decide(&LocalPolicy::Fallback, failure, alloc), Err(Error::Committed(_))));
            assert!(world.blobs.published(&unit.spec, alloc).unwrap().is_none());
            // Remove only the fault. The same retained accepted handle is consumable;
            // neither failure nor restoration is permission to repeat compilation.
            world.blobs.put_pack(&pack, alloc).unwrap();
            agent::run(&cfg, &unit, &mut reader, &never).unwrap()
        }
    };
    assert_eq!(arrived.source, Source::Published);
    assert_eq!(arrived.packs.as_slice(), &[pack.reference.clone()]);
    assert_eq!(arrived.values.get(&extra.key), Some(&(extra.kind, extra.bytes)));
    assert_eq!(arrived.compiled_here, 0);
    assert_eq!(compiles.load(Ordering::SeqCst), 0);
    assert_eq!(tails.load(Ordering::SeqCst), 0);
    assert_eq!(world.blobs.published(&unit.spec, alloc).unwrap().unwrap(),
        blaze_wire::pack_list::encode(&arrived.packs, alloc));
    let mut observer = world.client();
    assert_eq!(observer.call(Command::Terminal(binding.subscription)).unwrap(), Answer::Terminal(cancelled));
    one_slot_is_reusable(&mut observer, alloc);
    observer.release().unwrap();
}

/// The real carrier accepts the full manifest before the cache mirror exists. A new
/// session must finish delivery after the sole original subscriber cancelled and left.
#[test]
fn accepted_output_survives_last_cancellation_before_the_cache_mirror() {
    accepted_before_mirror(AcceptedPack::Present);
}

#[test]
fn a_missing_accepted_pack_after_last_cancellation_refuses_without_rebuilding() {
    accepted_before_mirror(AcceptedPack::Missing);
}
