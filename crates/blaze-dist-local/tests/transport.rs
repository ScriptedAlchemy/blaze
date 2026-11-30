//! Production Client framing and recovery over real, synchronously queued Unix bytes.
//! The queued peer supplies controlled wire faults; the shared driven peer supplies
//! the actual coordinator transcript against which the same Client is compared.

#![no_std]

mod common;

use blaze_dist::admission::{Admission, AdmissionConfig};
use blaze_dist::jobs::{Effect, ExecutionConfig, Jobs};
use blaze_dist_local::Error;
use blaze_dist_local::client::{ByteStream, Client, ConnectOpts, Connector, connect_ready};
use blaze_dist_local::coordinator::Config;
use blaze_dist_local::protocol::*;
use blaze_dist_local::server::{Server, frame};
use blaze_dist_local::sys::{Errno, IoError, Mutex, TempDir, UnixListener, UnixStream};
use blaze_own::{Arc, Vec, VecDeque};
use blaze_wire::{Ack, ErrorCode, ExecutionId, Limits, WireAlloc, WireError, WireString, WireVec, decode, encode};

use common::{DrivenConnector, TestClock, Transaction};

fn test_alloc() -> WireAlloc {
    blaze_own::testing::heap().shared()
}

#[derive(Clone)]
enum Reply {
    Bytes(WireVec<u8>),
    Eof,
    Silent,
}

type Plan = VecDeque<Reply, WireAlloc>;

fn plan(replies: &[Reply], alloc: WireAlloc) -> Plan {
    let mut plan = VecDeque::new_in(alloc);
    plan.extend(replies.iter().cloned());
    plan
}

fn reply(value: &ServerFrame, alloc: WireAlloc) -> Reply {
    Reply::Bytes(frame(&encode(value, alloc), alloc))
}

#[derive(Clone, Debug)]
struct Exchange {
    connection: u64,
    request_bytes: WireVec<u8>,
    response_bytes: WireVec<u8>,
}

struct QueuedState {
    listener: UnixListener,
    plans: VecDeque<Plan, WireAlloc>,
    opens: u64,
    exchanges: WireVec<Exchange>,
    read_sizes: WireVec<usize>,
}

#[derive(Clone)]
struct QueuedConnector {
    state: Arc<Mutex<QueuedState>, WireAlloc>,
    path: WireString,
    _directory: Arc<TempDir, WireAlloc>,
}

impl QueuedConnector {
    fn new(plans: &[Plan], alloc: WireAlloc) -> Self {
        let directory = TempDir::new("bq", alloc).unwrap();
        let path = directory.join("q.sock");
        let listener = UnixListener::bind_owner_only(path.as_str()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut queue = VecDeque::new_in(alloc);
        queue.extend(plans.iter().cloned());
        Self {
            state: Arc::new_in(Mutex::new(QueuedState {
                listener,
                plans: queue,
                opens: 0,
                exchanges: Vec::new_in(alloc),
                read_sizes: Vec::new_in(alloc),
            }), alloc),
            path,
            _directory: Arc::new_in(directory, alloc),
        }
    }

    fn client(&self, alloc: WireAlloc) -> Result<Client<Self>, Error> {
        Client::connect(ConnectOpts {
            connector: self.clone(), socket: self.path.as_str(), nonce: [7; 32], alloc,
        })
    }

    fn exchanges(&self) -> WireVec<Exchange> {
        self.state.lock().exchanges.clone()
    }

    fn opens(&self) -> u64 {
        self.state.lock().opens
    }
}

struct QueuedStream {
    stream: UnixStream,
    peer: Option<UnixStream>,
    replies: Plan,
    state: Arc<Mutex<QueuedState>, WireAlloc>,
    connection: u64,
    current: Option<usize>,
    alloc: WireAlloc,
}

impl Connector for QueuedConnector {
    type Stream = QueuedStream;

    fn open(&self, socket: &str, alloc: WireAlloc) -> Result<Self::Stream, Error> {
        assert_eq!(socket, self.path.as_str());
        let mut state = self.state.lock();
        let connection = state.opens;
        state.opens = connection.checked_add(1).unwrap();
        let replies = state.plans.pop_front().ok_or_else(|| IoError::from_errno(Errno::ConnRefused))?;
        let stream = connect_ready(socket, alloc)?;
        let peer = state.listener.accept()?;
        peer.set_nonblocking(true)?;
        Ok(QueuedStream {
            stream, peer: Some(peer), replies, state: self.state.clone(), connection,
            current: None, alloc,
        })
    }
}

impl ByteStream for QueuedStream {
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), IoError> {
        self.state.lock().read_sizes.push(bytes.len());
        // The production UnixStream byte adapter reads the queued kernel bytes.
        // No second thread has to publish code before this read's premise is true.
        ByteStream::read_exact(&mut self.stream, bytes)?;
        if let Some(index) = self.current {
            self.state.lock().exchanges.get_mut(index).unwrap().response_bytes.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), IoError> {
        // These controls use small fixed frames; every syscall remains nonblocking.
        assert!(bytes.len() <= 65_536, "queued control frame exceeds its bound");
        ByteStream::write_all(&mut self.stream, bytes)?;
        let peer = self.peer.as_mut().ok_or_else(|| IoError::from_errno(Errno::Pipe))?;
        let mut actual = Vec::with_capacity_in(bytes.len(), self.alloc);
        actual.resize(bytes.len(), 0);
        peer.read_exact(&mut actual)?;
        let mut state = self.state.lock();
        let index = state.exchanges.len();
        assert!(index < 64, "queued control exchange bound");
        state.exchanges.push(Exchange {
            connection: self.connection, request_bytes: actual, response_bytes: Vec::new_in(self.alloc),
        });
        self.current = Some(index);
        drop(state);
        match self.replies.pop_front().expect("queued peer reply plan exhausted") {
            Reply::Bytes(response) => {
                assert!(response.len() <= 65_536, "queued control response exceeds its bound");
                // A split physical header and body exercise framing across writes.
                let split = response.len().min(2);
                let (first, rest) = response.split_at_checked(split).unwrap();
                peer.write_all(first)?;
                peer.write_all(rest)?;
            }
            Reply::Eof => { self.peer.take(); }
            Reply::Silent => {}
        }
        Ok(())
    }
}

fn welcome() -> LocalWelcome {
    let hello = hello([7; 32]);
    LocalWelcome {
        transport: hello.transport, codec: hello.codec, terminal: hello.terminal,
        session: [2; 32], epoch: [3; 32], now_ms: 0, expires_ms: 100,
        max_frame: 1 << 20, next_request: 0, created: true,
    }
}

fn resumed(next_request: u64) -> LocalWelcome {
    LocalWelcome { created: false, next_request, ..welcome() }
}

fn response(sequence: u64) -> ServerFrame {
    let welcome = welcome();
    ServerFrame::Response(Response {
        epoch: welcome.epoch, session: welcome.session, sequence, answer: Answer::Ack(Ack {}),
    })
}

fn protocol_error<T>(result: Result<T, Error>, expected: &str) {
    match result {
        Err(Error::Protocol(message)) => assert!(message.contains(expected), "{message}"),
        Err(error) => panic!("expected protocol refusal {expected}, got {error:?}"),
        Ok(_) => panic!("expected protocol refusal {expected}"),
    }
}

struct Driven {
    connector: DrivenConnector,
    clock: Arc<TestClock, WireAlloc>,
    path: WireString,
    _directory: TempDir,
    alloc: WireAlloc,
}

impl Driven {
    fn new(config: Config, alloc: WireAlloc) -> Self {
        let directory = TempDir::new("bt", alloc).unwrap();
        let path = directory.join("t.sock");
        let clock = Arc::new_in(TestClock::default(), alloc);
        let jobs = Jobs::new(Admission::new(AdmissionConfig::default(), alloc), ExecutionConfig::default(), alloc);
        let server = Server::bind(path.as_str(), jobs, config, clock.clone(),
            |effects: &mut dyn Iterator<Item = (ExecutionId, Effect)>| {
                assert_eq!(effects.count(), 0, "no work is submitted by these carrier controls");
            }, alloc).unwrap();
        let connector = DrivenConnector::new(server, clock.clone(), alloc);
        Self { connector, clock, path, _directory: directory, alloc }
    }

    fn client(&self) -> Result<Client<DrivenConnector>, Error> {
        Client::connect(ConnectOpts {
            connector: self.connector.clone(), socket: self.path.as_str(), nonce: [7; 32], alloc: self.alloc,
        })
    }
}

impl Drop for Driven {
    fn drop(&mut self) {
        self.connector.shutdown();
    }
}

fn same_transcript(real: &[Transaction], queued: &[Exchange]) -> bool {
    real.len() == queued.len() && real.iter().zip(queued).all(|(real, queued)| {
        real.delivered && real.connection == queued.connection
            && real.request_bytes == queued.request_bytes
            && real.response_bytes.as_ref() == Some(&queued.response_bytes)
    })
}

struct TranscriptPair {
    real: WireVec<Transaction>,
    queued: WireVec<Exchange>,
}

fn observed_transcripts(alloc: WireAlloc) -> TranscriptPair {
    let driven = Driven::new(Config::default(), alloc);
    let mut client = driven.client().unwrap();
    let created = client.welcome.clone();
    client.reconnect(driven.path.as_str()).unwrap();
    let resumed = client.welcome.clone();
    client.release().unwrap();
    let real = driven.connector.transactions();
    assert_eq!(real.len(), 3);
    let mut plans = Vec::new_in(alloc);
    for connection in 0..2 {
        let mut replies = VecDeque::new_in(alloc);
        for transaction in real.iter().filter(|transaction| transaction.connection == connection) {
            replies.push_back(Reply::Bytes(transaction.response_bytes.as_ref().unwrap().clone()));
        }
        plans.push(replies);
    }
    let queued = QueuedConnector::new(&plans, alloc);
    let mut replay = queued.client(alloc).unwrap();
    assert_eq!(replay.welcome, created);
    replay.reconnect(queued.path.as_str()).unwrap();
    assert_eq!(replay.welcome, resumed);
    replay.release().unwrap();
    let actual = queued.exchanges();
    assert!(same_transcript(&real, &actual));
    assert_eq!(queued.opens(), 2);
    TranscriptPair { real, queued: actual }
}

/// The refinement: The production Client over the driven reactor and queued Unix peer
/// yields identical framed requests and actually read replies, including creation,
/// resume and release. Changed pending bytes or connection history cannot satisfy it.
#[test]
fn real_reactor_and_queued_socket_have_identical_client_transcripts() {
    let transcripts = observed_transcripts(test_alloc());
    assert!(same_transcript(&transcripts.real, &transcripts.queued));
}

#[test]
fn the_oracle_catches_changed_pending_transcripts() {
    let alloc = test_alloc();
    let transcripts = observed_transcripts(alloc);
    let mut corrupted = transcripts.queued.clone();
    let last = corrupted.last_mut().unwrap();
    let ClientFrame::Request(mut changed) = decode(last.request_bytes.get(4..).unwrap(), &Limits::DOCUMENTED, alloc).unwrap() else { panic!() };
    changed.sequence = changed.sequence.saturating_add(1);
    last.request_bytes = frame(&encode(&ClientFrame::Request(changed), alloc), alloc);
    assert!(!same_transcript(&transcripts.real, &corrupted), "the oracle must reject changed pending bytes");
    let mut corrupted = transcripts.queued;
    corrupted.last_mut().unwrap().connection = 0;
    assert!(!same_transcript(&transcripts.real, &corrupted), "the oracle must reject a different connection history");
}

#[test]
fn welcome_versions_bounds_and_resume_identity_are_checked_before_use() {
    let alloc = test_alloc();
    let valid = welcome();
    for invalid in [
        LocalWelcome { transport: valid.transport + 1, ..valid.clone() },
        LocalWelcome { codec: valid.codec + 1, ..valid.clone() },
        LocalWelcome { terminal: valid.terminal + 1, ..valid.clone() },
        LocalWelcome { max_frame: 0, ..valid.clone() },
        LocalWelcome { max_frame: Limits::DOCUMENTED.request + 1, ..valid.clone() },
    ] {
        let queued = QueuedConnector::new(&[plan(&[reply(&ServerFrame::Welcome(invalid), alloc)], alloc)], alloc);
        protocol_error(queued.client(alloc), "welcome-binding/version");
        assert_eq!(queued.opens(), 1);
    }
    for invalid in [
        LocalWelcome { epoch: [9; 32], ..resumed(0) },
        LocalWelcome { session: [9; 32], ..resumed(0) },
        LocalWelcome { created: true, ..resumed(0) },
    ] {
        let queued = QueuedConnector::new(&[
            plan(&[reply(&ServerFrame::Welcome(valid.clone()), alloc)], alloc),
            plan(&[reply(&ServerFrame::Welcome(invalid), alloc)], alloc),
        ], alloc);
        let mut client = queued.client(alloc).unwrap();
        protocol_error(client.reconnect(queued.path.as_str()), "welcome-binding/version");
        assert_eq!(client.welcome, valid);
        assert_eq!(queued.opens(), 2);
    }
    // A repeated creation nonce legitimately answers with the same existing lifetime.
    let queued = QueuedConnector::new(&[plan(&[reply(&ServerFrame::Welcome(resumed(0)), alloc)], alloc)], alloc);
    assert!(!queued.client(alloc).unwrap().welcome.created);
}

#[test]
fn io_recovery_reuses_exact_pending_bytes_for_both_permitted_resume_states() {
    let alloc = test_alloc();
    for next in [0, 1] {
        let queued = QueuedConnector::new(&[
            plan(&[reply(&ServerFrame::Welcome(welcome()), alloc), Reply::Eof], alloc),
            plan(&[reply(&ServerFrame::Welcome(resumed(next)), alloc), reply(&response(0), alloc)], alloc),
        ], alloc);
        let mut client = queued.client(alloc).unwrap();
        assert_eq!(client.call(Command::Release(Release {})).unwrap(), Answer::Ack(Ack {}));
        assert_eq!(queued.opens(), 2);
        let exchanges = queued.exchanges();
        assert_eq!(exchanges.len(), 4);
        let original = exchanges.get(1).unwrap();
        let retried = exchanges.get(3).unwrap();
        assert_eq!(original.request_bytes, retried.request_bytes);
        let ClientFrame::Hello(hello) = decode(exchanges.get(2).unwrap().request_bytes.get(4..).unwrap(), &Limits::DOCUMENTED, alloc).unwrap() else { panic!() };
        assert_eq!(hello.resume, Some(welcome().session));
        assert_eq!(hello.epoch, Some(welcome().epoch));
        assert!(!client.welcome.created);
    }
}

#[test]
fn resume_gaps_and_bad_answers_preserve_the_pending_request() {
    let alloc = test_alloc();
    for next in [2, u64::MAX] {
        let queued = QueuedConnector::new(&[
            plan(&[reply(&ServerFrame::Welcome(welcome()), alloc), Reply::Eof], alloc),
            plan(&[reply(&ServerFrame::Welcome(resumed(next)), alloc)], alloc),
        ], alloc);
        let mut client = queued.client(alloc).unwrap();
        protocol_error(client.call(Command::Release(Release {})), "resume-request-gap");
        protocol_error(client.call(Command::Release(Release {})), "retry pending request first");
        protocol_error(client.release(), "pending-request");
        assert_eq!(queued.opens(), 2);
        assert_eq!(queued.exchanges().len(), 3);
    }
    let ServerFrame::Response(valid) = response(0) else { panic!() };
    for invalid in [
        Response { epoch: [9; 32], ..valid.clone() },
        Response { session: [9; 32], ..valid.clone() },
        Response { sequence: 1, ..valid.clone() },
        Response { answer: Answer::KillAck(KillAnswer { accepted: true }), ..valid.clone() },
    ] {
        let queued = QueuedConnector::new(&[plan(&[
            reply(&ServerFrame::Welcome(welcome()), alloc),
            reply(&ServerFrame::Response(invalid), alloc),
            reply(&response(0), alloc),
            reply(&response(1), alloc),
        ], alloc)], alloc);
        let mut client = queued.client(alloc).unwrap();
        protocol_error(client.call(Command::Release(Release {})), "binding");
        protocol_error(client.call(Command::Release(Release {})), "retry pending request first");
        protocol_error(client.release(), "pending-request");
        assert_eq!(queued.exchanges().len(), 2);
        assert_eq!(client.retry().unwrap(), Answer::Ack(Ack {}));
        assert_eq!(client.call(Command::Release(Release {})).unwrap(), Answer::Ack(Ack {}));
        let exchanges = queued.exchanges();
        assert_eq!(exchanges.get(1).unwrap().request_bytes, exchanges.get(2).unwrap().request_bytes);
        let ClientFrame::Request(next) = decode(exchanges.get(3).unwrap().request_bytes.get(4..).unwrap(), &Limits::DOCUMENTED, alloc).unwrap() else { panic!() };
        assert_eq!(next.sequence, 1);
        assert_eq!(queued.opens(), 1);
    }
}

#[test]
fn io_recovery_is_bounded_and_protocol_refusal_never_creates_a_lifetime() {
    let alloc = test_alloc();
    let queued = QueuedConnector::new(&[
        plan(&[reply(&ServerFrame::Welcome(welcome()), alloc), Reply::Silent], alloc),
        plan(&[reply(&ServerFrame::Welcome(resumed(0)), alloc), Reply::Silent], alloc),
    ], alloc);
    let mut client = queued.client(alloc).unwrap();
    let Err(Error::Io(error)) = client.call(Command::Release(Release {})) else { panic!() };
    assert!(error.is_would_block());
    assert_eq!(queued.opens(), 2, "one initial connection and exactly one IO recovery");
    let exchanges = queued.exchanges();
    assert_eq!(exchanges.len(), 4);
    assert_eq!(exchanges.get(1).unwrap().request_bytes, exchanges.get(3).unwrap().request_bytes);
    protocol_error(client.release(), "pending-request");

    let refused = reply(&ServerFrame::Error(WireError::new(ErrorCode::Malformed, format_args!("expired lifetime"), alloc)), alloc);
    let queued = QueuedConnector::new(&[plan(&[
        reply(&ServerFrame::Welcome(welcome()), alloc), refused.clone(),
    ], alloc)], alloc);
    let mut client = queued.client(alloc).unwrap();
    protocol_error(client.call(Command::Release(Release {})), "request refused");
    assert_eq!(queued.opens(), 1);

    let queued = QueuedConnector::new(&[
        plan(&[reply(&ServerFrame::Welcome(welcome()), alloc), Reply::Silent], alloc),
        plan(&[refused], alloc),
    ], alloc);
    let mut client = queued.client(alloc).unwrap();
    protocol_error(client.call(Command::Release(Release {})), "hello refused");
    assert_eq!(queued.opens(), 2, "expired resume must not silently create a third connection");
}

#[test]
fn response_header_body_and_eof_follow_the_production_decoder_bounds() {
    let alloc = test_alloc();
    let valid = reply(&ServerFrame::Welcome(welcome()), alloc);
    let queued = QueuedConnector::new(&[plan(&[valid.clone()], alloc)], alloc);
    assert!(queued.client(alloc).is_ok());
    let sizes = queued.state.lock().read_sizes.clone();
    let Reply::Bytes(framed) = valid else { panic!() };
    assert_eq!(sizes.as_slice(), &[4, framed.len() - 4]);
    for size in [0u32, (1 << 20) + 1] {
        let queued = QueuedConnector::new(&[plan(&[
            Reply::Bytes(Vec::from_slice_in(&size.to_be_bytes(), alloc)),
        ], alloc)], alloc);
        protocol_error(queued.client(alloc), "response-size");
        assert_eq!(queued.state.lock().read_sizes.as_slice(), &[4]);
    }
    for truncated in [&[0u8, 0][..], &[0, 0, 0, 2, 0][..]] {
        let queued = QueuedConnector::new(&[plan(&[
            Reply::Bytes(Vec::from_slice_in(truncated, alloc)),
        ], alloc)], alloc);
        assert!(matches!(queued.client(alloc), Err(Error::Io(_))));
        assert_eq!(queued.opens(), 1);
    }
    let queued = QueuedConnector::new(&[plan(&[Reply::Eof], alloc)], alloc);
    let Err(Error::Io(error)) = queued.client(alloc) else { panic!() };
    assert_eq!(error.errno(), Errno::ConnReset);
    let queued = QueuedConnector::new(&[plan(&[
        Reply::Bytes(Vec::from_slice_in(&[0, 0, 0, 1, 0xff], alloc)),
    ], alloc)], alloc);
    protocol_error(queued.client(alloc), "response-codec");
}

#[test]
fn protocol_time_changes_expiry_but_extra_fixture_work_does_not() {
    let alloc = test_alloc();
    let driven = Driven::new(Config { session_ms: 20, ..Config::default() }, alloc);
    let mut client = driven.client().unwrap();
    let original = client.welcome.clone();
    let mut harness_turns = 0;
    for _ in 0..128 {
        driven.connector.turn().unwrap();
        harness_turns += 1;
    }
    assert_eq!(harness_turns, 128);
    assert_eq!(driven.clock.current(), 0);
    client.reconnect(driven.path.as_str()).unwrap();
    assert_eq!(client.welcome.session, original.session);
    assert_eq!(client.welcome.expires_ms, original.expires_ms);
    driven.connector.advance(21).unwrap();
    protocol_error(client.reconnect(driven.path.as_str()), "hello refused");
    let transactions = driven.connector.transactions();
    assert_eq!(transactions.len(), 3);
    assert_eq!(transactions.last().unwrap().at_ms, 21);
    assert!(matches!(&transactions.last().unwrap().response, Some(ServerFrame::Error(_))));
}

#[test]
#[should_panic(expected = "driven transport exhausted")]
fn missing_reactor_progress_is_a_finite_fixture_failure() {
    let alloc = test_alloc();
    let driven = Driven::new(Config::default(), alloc);
    driven.connector.suppress_turns(true);
    // The real kernel connection and Hello bytes exist, but the real reactor is
    // deliberately never turned. Client must not recover this as ordinary IO.
    let _ = driven.client();
    panic!("the missing-progress fault was not reached");
}
