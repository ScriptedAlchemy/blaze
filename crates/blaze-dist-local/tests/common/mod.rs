//! One explicitly driven real Unix carrier for semantic protocol tests.
//! Client framing, coordinator decisions and server turns are production code. Only
//! protocol time, progress ownership and selected byte delivery are test capabilities.

use core::sync::atomic::{AtomicU64, Ordering};

use blaze_dist_local::Error;
use blaze_dist_local::client::{ByteStream, Connector, connect_ready};
use blaze_dist_local::protocol::{ClientFrame, Command, ServerFrame};
use blaze_dist_local::server::{Clock, Reactor, Server};
use blaze_dist_local::sys::{Errno, IoError, Mutex, UnixStream};
use blaze_own::{Arc, Vec, VecDeque};
use blaze_wire::{Limits, WireAlloc, WireString, WireVec, decode};

// A documented maximum frame needs at most 2049 server reads of 8192 bytes.
// This finite work allowance also covers socket backpressure without a wall clock.
const MAX_TURNS: usize = 4096;
const MAX_TRANSACTIONS: usize = 65_536;

#[derive(Default)]
pub(super) struct TestClock(AtomicU64);

impl TestClock {
    pub(super) fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.current()
    }
}

/// An observed client frame and the reply bytes actually read from its real peer.
#[derive(Clone, Debug)]
pub(super) struct Transaction {
    pub(super) connection: u64,
    pub(super) at_ms: u64,
    pub(super) request: ClientFrame,
    pub(super) response: Option<ServerFrame>,
    pub(super) delivered: bool,
    pub(super) request_bytes: WireVec<u8>,
    pub(super) response_bytes: Option<WireVec<u8>>,
}

struct State {
    reactor: Option<Reactor<Arc<TestClock, WireAlloc>>>,
    transactions: WireVec<Transaction>,
    next_connection: u64,
    suppress_worker_events: bool,
    suppress_turns: bool,
}

impl State {
    fn turn(&mut self) -> Result<(), Error> {
        let Some(reactor) = self.reactor.as_mut() else {
            return Err(IoError::from_errno(Errno::ConnReset).into());
        };
        if !self.suppress_turns {
            reactor.turn()?;
        }
        Ok(())
    }

    fn record(&mut self, transaction: Transaction) -> usize {
        assert!(self.transactions.len() < MAX_TRANSACTIONS, "driven transcript exhausted");
        let index = self.transactions.len();
        self.transactions.push(transaction);
        index
    }
}

#[derive(Clone)]
pub(super) struct DrivenConnector {
    state: Arc<Mutex<State>, WireAlloc>,
    clock: Arc<TestClock, WireAlloc>,
    alloc: WireAlloc,
}

impl DrivenConnector {
    pub(super) fn new(
        server: Server<Arc<TestClock, WireAlloc>>,
        clock: Arc<TestClock, WireAlloc>,
        alloc: WireAlloc,
    ) -> Self {
        Self {
            state: Arc::new_in(Mutex::new(State {
                reactor: Some(server.into_reactor()),
                transactions: Vec::new_in(alloc),
                next_connection: 0,
                suppress_worker_events: false,
                suppress_turns: false,
            }), alloc),
            clock,
            alloc,
        }
    }

    pub(super) fn turn(&self) -> Result<(), Error> {
        self.state.lock().turn()
    }

    pub(super) fn advance(&self, now: u64) -> Result<(), Error> {
        let mut state = self.state.lock();
        self.clock.0.store(now, Ordering::Release);
        state.turn()
    }

    pub(super) fn shutdown(&self) {
        // Taking the owner closes it even while client/worker connector clones live.
        // Release the fixture lock before invoking the caller-owned effect callback.
        let reactor = self.state.lock().reactor.take();
        if let Some(reactor) = reactor {
            reactor.shutdown();
        }
    }

    pub(super) fn transactions(&self) -> WireVec<Transaction> {
        self.state.lock().transactions.clone()
    }

    pub(super) fn suppress_worker_events(&self, suppress: bool) {
        self.state.lock().suppress_worker_events = suppress;
    }

    /// A planted missing-progress fault: it must fail the finite fixture oracle.
    pub(super) fn suppress_turns(&self, suppress: bool) {
        self.state.lock().suppress_turns = suppress;
    }
}

impl Connector for DrivenConnector {
    type Stream = DrivenStream;

    fn open(&self, socket: &str, alloc: WireAlloc) -> Result<Self::Stream, Error> {
        let mut state = self.state.lock();
        // Accept the previous queued peer before starting another immediate connect.
        // No blocking connect, real-time deadline, or fixed-clock poll loop is hidden here.
        state.turn()?;
        let stream = connect_ready(socket, alloc)?;
        let connection = state.next_connection;
        state.next_connection = connection.checked_add(1).expect("driven connection counter exhausted");
        state.turn()?;
        Ok(DrivenStream {
            stream,
            connector: self.clone(),
            connection,
            sent: Frames::new(alloc),
            received: Frames::new(alloc),
            pending: VecDeque::new_in(alloc),
        })
    }
}

/// Bounded observation only; malformed bytes still reach the production decoder.
struct Frames {
    bytes: WireVec<u8>,
    disabled: bool,
}

impl Frames {
    fn new(alloc: WireAlloc) -> Self {
        Self { bytes: Vec::new_in(alloc), disabled: false }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.disabled {
            return;
        }
        let maximum = usize::try_from(Limits::DOCUMENTED.request).unwrap().saturating_add(4);
        if self.bytes.len().saturating_add(bytes.len()) > maximum {
            self.disabled = true;
            self.bytes.clear();
            return;
        }
        self.bytes.extend_from_slice(bytes);
    }

    fn next(&mut self, alloc: WireAlloc) -> Option<WireVec<u8>> {
        let header = self.bytes.first_chunk::<4>()?;
        let size = u32::from_be_bytes(*header);
        if size == 0 || size > Limits::DOCUMENTED.request {
            self.disabled = true;
            self.bytes.clear();
            return None;
        }
        let end = usize::try_from(size).ok()?.checked_add(4)?;
        let framed = Vec::from_slice_in(self.bytes.get(..end)?, alloc);
        self.bytes.drain(..end);
        Some(framed)
    }
}

pub(super) struct DrivenStream {
    stream: UnixStream,
    connector: DrivenConnector,
    connection: u64,
    sent: Frames,
    received: Frames,
    pending: VecDeque<usize, WireAlloc>,
}

impl DrivenStream {
    fn observe_sent(&mut self, bytes: &[u8], state: &mut State) {
        self.sent.append(bytes);
        while let Some(framed) = self.sent.next(self.connector.alloc) {
            let body = framed.get(4..).expect("observed frame has its header");
            if let Ok(request) = decode::<ClientFrame>(body, &Limits::DOCUMENTED, self.connector.alloc) {
                let index = state.record(Transaction {
                    connection: self.connection,
                    at_ms: self.connector.clock.current(),
                    request,
                    response: None,
                    delivered: true,
                    request_bytes: framed,
                    response_bytes: None,
                });
                self.pending.push_back(index);
            }
        }
    }

    fn observe_received(&mut self, bytes: &[u8], state: &mut State) {
        self.received.append(bytes);
        while let Some(framed) = self.received.next(self.connector.alloc) {
            let body = framed.get(4..).expect("observed frame has its header");
            if let Ok(response) = decode::<ServerFrame>(body, &Limits::DOCUMENTED, self.connector.alloc)
                && let Some(index) = self.pending.pop_front()
            {
                let transaction = state.transactions.get_mut(index).expect("recorded request index");
                transaction.response = Some(response);
                transaction.response_bytes = Some(framed);
            }
        }
    }

    fn turn(state: &mut State) -> Result<(), IoError> {
        match state.turn() {
            Ok(()) => Ok(()),
            Err(Error::Io(error)) if state.reactor.is_none() => Err(error),
            Err(error) => panic!("driven reactor failed: {error:?}"),
        }
    }

    pub(super) fn read_exact(&mut self, mut bytes: &mut [u8]) -> Result<(), IoError> {
        let shared = self.connector.state.clone();
        let mut state = shared.lock();
        for _ in 0..MAX_TURNS {
            if bytes.is_empty() {
                return Ok(());
            }
            Self::turn(&mut state)?;
            match self.stream.read(bytes) {
                Ok(0) => return Err(IoError::from_errno(Errno::ConnReset)),
                Ok(count) => {
                    let (read, rest) = bytes.split_at_mut_checked(count).expect("kernel read bound");
                    self.observe_received(read, &mut state);
                    bytes = rest;
                }
                Err(error) if error.is_would_block() => {}
                Err(error) => return Err(error),
            }
        }
        assert!(bytes.is_empty(), "driven transport exhausted {MAX_TURNS} read turns: connection {}, {} bytes remain, pending {:?}", self.connection, bytes.len(), self.pending);
        Ok(())
    }

    pub(super) fn write_all(&mut self, mut bytes: &[u8]) -> Result<(), IoError> {
        let shared = self.connector.state.clone();
        let mut state = shared.lock();
        if state.reactor.is_none() {
            return Err(IoError::from_errno(Errno::ConnReset));
        }
        // Client writes one complete encoded frame. A selected heartbeat fault
        // records those produced bytes and withholds them before any socket write.
        if state.suppress_worker_events && self.sent.bytes.is_empty()
            && let Some(header) = bytes.first_chunk::<4>()
            && usize::try_from(u32::from_be_bytes(*header)).ok() == bytes.len().checked_sub(4)
            && let Some(body) = bytes.get(4..)
            && let Ok(request @ ClientFrame::Request(_)) = decode::<ClientFrame>(body, &Limits::DOCUMENTED, self.connector.alloc)
            && matches!(&request, ClientFrame::Request(request) if matches!(&request.command, Command::WorkerEvents(_)))
        {
            state.record(Transaction {
                connection: self.connection,
                at_ms: self.connector.clock.current(),
                request,
                response: None,
                delivered: false,
                request_bytes: Vec::from_slice_in(bytes, self.connector.alloc),
                response_bytes: None,
            });
            return Err(IoError::with_message(Errno::ConnReset,
                WireString::from_str_in("selected WorkerEvents delivery was suppressed", self.connector.alloc)));
        }
        for _ in 0..MAX_TURNS {
            if bytes.is_empty() {
                return Ok(());
            }
            match self.stream.write(bytes) {
                Ok(0) => return Err(IoError::from_errno(Errno::Pipe)),
                Ok(count) => {
                    let (written, rest) = bytes.split_at_checked(count).expect("kernel write bound");
                    self.observe_sent(written, &mut state);
                    bytes = rest;
                }
                Err(error) if error.is_would_block() => {}
                Err(error) => return Err(error),
            }
            // Even a partial raw-frame write physically reaches the real reactor
            // before this operation returns or the caller drops the connection.
            Self::turn(&mut state)?;
        }
        assert!(bytes.is_empty(), "driven transport exhausted {MAX_TURNS} write turns: connection {}, {} bytes remain, pending {:?}", self.connection, bytes.len(), self.pending);
        Ok(())
    }
}

impl ByteStream for DrivenStream {
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), IoError> {
        Self::read_exact(self, bytes)
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), IoError> {
        Self::write_all(self, bytes)
    }
}
