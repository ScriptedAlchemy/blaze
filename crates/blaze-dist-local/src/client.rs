//! Blocking CLI/client IO over the carrier's nonblocking server. A lost response leaves the
//! exact pending request available for retry, including after reconnect.

use blaze_own::{Vec, format_in};
use blaze_wire::{Digest, Limits, WireAlloc, WireString, decode, encode};

use crate::Error;
use crate::protocol::*;
use crate::server::frame;
use crate::sys::{IoError, UnixStream};

mod socket;
pub use socket::{SocketConnector, connect_ready};

/// Owned byte transport beneath the shared carrier framing and session state.
pub trait ByteStream: Send {
    /// Fill the complete destination or return the transport's error.
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), IoError>;
    /// Write the complete frame or return the transport's error.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), IoError>;
}

impl ByteStream for UnixStream {
    // recursion: calls another impl; UnixStream's inherent read_exact uses an iterative IO loop.
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), IoError> {
        Self::read_exact(self, bytes)
    }

    // recursion: calls another impl; UnixStream's inherent write_all uses an iterative IO loop.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), IoError> {
        Self::write_all(self, bytes)
    }
}

/// Explicit connection capability, retained for every reconnect and fresh lifetime.
/// A session may borrow its factory's owner; opening a stream does not require duplicating it.
pub trait Connector: Send + Sync {
    /// Owned byte transport returned by this capability.
    type Stream: ByteStream;
    /// Open one connection. Protocol Hello/Welcome validation belongs to [`Client`].
    fn open(&self, socket: &str, alloc: WireAlloc) -> Result<Self::Stream, Error>;
}

impl<C: Connector + ?Sized> Connector for &C {
    type Stream = C::Stream;

    fn open(&self, socket: &str, alloc: WireAlloc) -> Result<Self::Stream, Error> {
        <C as Connector>::open(*self, socket, alloc)
    }
}

/// Named capabilities and identity for a new client lifetime.
#[blaze::args]
pub struct ConnectOpts<'a, C: Connector> {
    /// Connection capability used initially and for every subsequent reconnect.
    pub connector: C,
    /// Coordinator socket name.
    pub socket: &'a str,
    /// Idempotent creation nonce, not a session authority.
    pub nonce: Digest,
    /// Allocator for frames and retained retry state.
    pub alloc: WireAlloc,
}

/// Local client with immutable retry state. Session labels are lifetime identities, not capabilities.
pub struct Client<C: Connector = SocketConnector> {
    stream: C::Stream,
    connector: C,
    socket: WireString,
    /// Clock, versions, epoch and bounds from the most recent handshake. Verified job
    /// traffic can extend expiry; reconnect refreshes expires_ms without changing identity.
    pub welcome: LocalWelcome,
    next: u64,
    pending: Option<Request>,
    alloc: WireAlloc,
}

#[blaze::args]
struct HandshakeOpts<'a, C: Connector> {
    connector: &'a C,
    socket: &'a str,
    hello: LocalHello,
    alloc: WireAlloc,
}

struct Connected<S> {
    stream: S,
    welcome: LocalWelcome,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "a hello is sent once; its one caller gives it up"
)]
fn connect<C: Connector>(given: HandshakeOpts<'_, C>) -> Result<Connected<C::Stream>, Error> {
    let alloc = given.alloc;
    let hello = given.hello;
    let mut stream = given.connector.open(given.socket, alloc)?;
    stream.write_all(&frame(&encode(&ClientFrame::Hello(hello.clone()), alloc), alloc))?;
    let response = read(&mut stream, 1 << 20, alloc)?;
    let ServerFrame::Welcome(welcome) = response else {
        return Err(Error::Protocol(format_in!(alloc, "hello refused: {response:?}")));
    };
    let resumes = hello.resume.is_some();
    if welcome.transport != hello.transport
        || welcome.codec != hello.codec
        || welcome.terminal != hello.terminal
        || welcome.max_frame == 0
        || welcome.max_frame > Limits::DOCUMENTED.request
        // A creation must not answer as a resume of some other lifetime, and a resume must
        // answer with exactly the label it named.
        || (resumes && (welcome.created || Some(welcome.session) != hello.resume))
        || hello.epoch.is_some_and(|epoch| epoch != welcome.epoch)
    {
        return Err(Error::Protocol(WireString::from_str_in("welcome-binding/version", alloc)));
    }
    Ok(Connected { stream, welcome })
}

fn read<S: ByteStream>(stream: &mut S, max_frame: u32, alloc: WireAlloc) -> Result<ServerFrame, Error> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header);
    if size == 0 || size > max_frame {
        return Err(Error::Protocol(WireString::from_str_in("response-size", alloc)));
    }
    let body_len = usize::try_from(size)
        .map_err(|_| Error::Protocol(WireString::from_str_in("response-size", alloc)))?;
    let mut body = Vec::with_capacity_in(body_len, alloc);
    body.resize(body_len, 0);
    stream.read_exact(&mut body)?;
    decode(&body, &Limits::DOCUMENTED, alloc)
        .map_err(|e| Error::Protocol(format_in!(alloc, "response-codec: {e:?}")))
}

impl<C: Connector> Client<C> {
    /// Allocator owned by this client.
    pub(crate) const fn alloc(&self) -> WireAlloc {
        self.alloc
    }

    /// The same connection capability used by this client's initial handshake and retries.
    pub const fn connector(&self) -> &C {
        &self.connector
    }

    /// Create a new daemon-issued lifetime. `nonce` only makes a retried creation
    /// idempotent while that lifetime is live; it is not a capability or an authority.
    pub fn connect(given: ConnectOpts<'_, C>) -> Result<Self, Error> {
        let Connected { stream, welcome } = connect(HandshakeOpts {
            connector: &given.connector,
            socket: given.socket,
            hello: hello(given.nonce),
            alloc: given.alloc,
        })?;
        Ok(Self {
            next: welcome.next_request,
            welcome,
            stream,
            connector: given.connector,
            socket: WireString::from_str_in(given.socket, given.alloc),
            pending: None,
            alloc: given.alloc,
        })
    }

    /// Resume this same lifetime and epoch. A pending request is never changed, skipped or
    /// carried into a new lifetime: an expired lifetime refuses this and the caller decides
    /// explicitly whether to create a fresh one and re-issue its work.
    pub fn reconnect(&mut self, path: &str) -> Result<(), Error> {
        let Connected { stream, welcome } = connect(HandshakeOpts {
            connector: &self.connector,
            socket: path,
            hello: resume(self.welcome.session, self.welcome.epoch),
            alloc: self.alloc,
        })?;
        if let Some(pending) = &self.pending {
            if welcome.next_request != pending.sequence
                && welcome.next_request != pending.sequence.saturating_add(1)
            {
                return Err(Error::Protocol(WireString::from_str_in("resume-request-gap", self.alloc)));
            }
        } else if welcome.next_request != self.next {
            return Err(Error::Protocol(WireString::from_str_in("resume-request-gap", self.alloc)));
        }
        self.stream = stream;
        self.socket = WireString::from_str_in(path, self.alloc);
        self.welcome = welcome;
        Ok(())
    }

    /// End this lifetime deliberately. The daemon journals the answer first, then removes the
    /// session, so capacity returns at once instead of at the fixed lifetime. Nothing of it
    /// can be resumed afterwards; a pending request is refused rather than migrated.
    pub fn release(&mut self) -> Result<(), Error> {
        if self.pending.is_some() {
            return Err(Error::Protocol(WireString::from_str_in(
                "pending-request: it is never migrated",
                self.alloc,
            )));
        }
        self.call(Command::Release(Release {}))?;
        Ok(())
    }

    /// Submit a new command only after the previous response is bound and decoded.
    /// One IO failure resumes this same session and retries its identical pending bytes.
    /// Protocol refusal or genuine lifetime expiry never creates a replacement session.
    pub fn call(&mut self, command: Command) -> Result<Answer, Error> {
        if self.pending.is_some() {
            return Err(Error::Protocol(WireString::from_str_in(
                "retry pending request first",
                self.alloc,
            )));
        }
        self.pending = Some(Request {
            epoch: self.welcome.epoch,
            session: self.welcome.session,
            sequence: self.next,
            command,
        });
        match self.retry() {
            Err(Error::Io(_)) => {
                let socket = self.socket.clone();
                self.reconnect(socket.as_str())?;
                self.retry()
            }
            answer => answer,
        }
    }

    /// Resend the pending bytes unchanged. IO/disconnect errors retain them.
    pub fn retry(&mut self) -> Result<Answer, Error> {
        let pending = self
            .pending
            .as_ref()
            .ok_or_else(|| Error::Protocol(WireString::from_str_in("no pending request", self.alloc)))?;
        let bytes = encode(&ClientFrame::Request(pending.clone()), self.alloc);
        let max_frame = usize::try_from(self.welcome.max_frame).unwrap_or(usize::MAX);
        if bytes.len() > max_frame {
            return Err(Error::Protocol(WireString::from_str_in("request-size", self.alloc)));
        }
        self.stream.write_all(&frame(&bytes, self.alloc))?;
        let response = read(&mut self.stream, self.welcome.max_frame, self.alloc)?;
        let ServerFrame::Response(response) = response else {
            return Err(Error::Protocol(format_in!(self.alloc, "request refused: {response:?}")));
        };
        if response.epoch != pending.epoch
            || response.session != pending.session
            || response.sequence != pending.sequence
        {
            return Err(Error::Protocol(WireString::from_str_in("response-binding", self.alloc)));
        }
        validate_answer(&pending.command, &response.answer, self.alloc)?;
        self.next = self.next.saturating_add(1);
        self.pending = None;
        Ok(response.answer)
    }
}

fn validate_answer(command: &Command, answer: &Answer, alloc: WireAlloc) -> Result<(), Error> {
    let matched = match (command, answer) {
        (_, Answer::Error(_)) => true,
        (Command::Release(_), Answer::Ack(_)) => true,
        (Command::Submit(s), Answer::Binding(b)) => b.subscription.content == s.content,
        (Command::Submit(s), Answer::AcceptedPublication(p)) => p.content == s.content,
        (Command::Subscribe(s), Answer::Binding(b)) => {
            b.subscription.content == s.content && b.subscription.execution == s.execution
        }
        (Command::Resume(s), Answer::Binding(b)) => b.subscription == *s,
        (Command::Events(r), Answer::Events(page)) => {
            let limit = usize::try_from(r.limit).unwrap_or(usize::MAX);
            page.binding == r.binding
                && page.events.len() <= limit
                && page.events.windows(2).all(|w| {
                    matches!(w, [a, b] if a.sequence < b.sequence)
                })
                && page.events.first().is_none_or(|e| e.sequence > r.from)
                && page.next == page.events.last().map_or(r.from, |e| e.sequence)
        }
        (Command::Cancel(_), Answer::Ack(_)) => true,
        (Command::Join(_), Answer::Join(_)) => true,
        (Command::Lease(r), Answer::Lease(a)) => a.grant.as_ref().is_none_or(|g| {
            g.lease.execution == r.request.execution
                && g.lease.attempt == r.request.attempt
                && g.lease.holder == r.executor
        }),
        (Command::Result(_), Answer::Result(_)) => true,
        (Command::WorkerEvents(_), Answer::WorkerEvents(_)) => true,
        (Command::KillAck(_), Answer::KillAck(_)) => true,
        (Command::RetireAssignment(_), Answer::Ack(_)) => true,
        (Command::OwnedAssignment(_), Answer::OwnedAssignment(_)) => true,
        (Command::Claim(c), Answer::Claimed(claimed)) => {
            admission_matches(&claimed.admission, c.content, c.execution, claimed.attempt)
        }
        (Command::ResolvePublication(r), Answer::AdmissionState(state)) => {
            !matches!(state, AdmissionState::Resolving(_))
                && admission_matches(state, r.content, r.execution, r.attempt)
        }
        (Command::Packs(_), Answer::Packs(_)) => true,
        (Command::CommitPublication(_), Answer::Publication(_)) => true,
        (Command::Publication(_), Answer::Publication(_)) => true,
        (Command::DeliverPublication(_), Answer::Ack(_)) => true,
        (Command::Terminal(s), Answer::Terminal(t)) => {
            t.subscription == *s
                && t.value.as_ref().is_none_or(|value| {
                    value.execution == s.execution
                        && value.subscriber == s.subscriber
                        && value.termination.is_valid()
                })
        }
        _ => false,
    };
    if matched {
        Ok(())
    } else {
        Err(Error::Protocol(WireString::from_str_in("answer-command-binding", alloc)))
    }
}

fn admission_matches(
    state: &AdmissionState,
    content: blaze_wire::JobContent,
    execution: blaze_wire::ExecutionId,
    attempt: blaze_wire::Attempt,
) -> bool {
    match state {
        AdmissionState::Resolving(_) => true,
        AdmissionState::Compile(ready) => ready.execution == execution && ready.attempt == attempt,
        AdmissionState::Accepted(accepted) => {
            accepted.content == content
                && accepted.execution == execution
                && accepted.accepted_attempt <= attempt
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blaze_wire::{Ack, Attempt, Bytes, ExecutionId, JobContent, Reservation};

    #[test]
    fn accepted_and_compile_ready_answers_keep_their_request_identity() {
        let alloc = blaze_own::testing::heap().shared();
        let content = JobContent([1; 32]);
        let execution = ExecutionId(7);
        let attempt = Attempt(3);
        let submit = Command::Submit(Submission {
            content,
            request: Bytes { bytes: Vec::new_in(alloc) },
            need: Reservation { memory: 1, cpus: 1, disk: 1 },
        });
        let accepted = AcceptedPublication {
            content, execution, accepted_attempt: attempt, packs: Vec::new_in(alloc), delivered: false,
        };
        // An accepted hit is valid without any subscriber or original carrier session.
        assert!(validate_answer(&submit, &Answer::AcceptedPublication(accepted.clone()), alloc).is_ok());
        let wrong = AcceptedPublication { content: JobContent([2; 32]), ..accepted.clone() };
        assert!(validate_answer(&submit, &Answer::AcceptedPublication(wrong), alloc).is_err());
        let claim = Command::Claim(Claim { content, execution, claimant: [3; 32] });
        for ready in [
            CompileReady { execution: ExecutionId(8), attempt },
            CompileReady { execution, attempt: Attempt(2) },
        ] {
            let answer = Answer::Claimed(Claimed {
                executor: Some(WireString::from_str_in("exec:1", alloc)),
                attempt, lead: true, admission: AdmissionState::Compile(ready),
            });
            assert!(validate_answer(&claim, &answer, alloc).is_err());
        }
        let resolve = Command::ResolvePublication(ResolvePublication {
            content, execution, attempt, executor: WireString::from_str_in("exec:1", alloc), packs: None,
        });
        assert!(validate_answer(&resolve, &Answer::AdmissionState(AdmissionState::Resolving(Ack {})), alloc).is_err());
        assert!(validate_answer(&resolve, &Answer::AdmissionState(AdmissionState::Compile(CompileReady {
            execution, attempt,
        })), alloc).is_ok());
        let future = AcceptedPublication { accepted_attempt: Attempt(4), ..accepted };
        assert!(validate_answer(&resolve, &Answer::AdmissionState(AdmissionState::Accepted(future)), alloc).is_err());
    }
}
