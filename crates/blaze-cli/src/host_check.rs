//! The installer's native host check, before its active release changes. A real timer wait
//! constructs the Linux wait ring, including its registered wait region; a fresh parker
//! then exercises the native address wait. Each has a one-millisecond absolute deadline.
//! The check opens no checkout or store and starts no subprocess, so its caller can bound
//! the one process without inheriting a compiler's detached journal and GC helpers.
//!
//! This checks that the native operations work here. It does not detect the historical
//! futex-accounting fixes: the installer's supported-kernel policy remains a separate gate.

use core::{fmt, time::Duration};

use blaze_core::wait::{self, Deadline, WaitError, Waited};
use bstd::{Cx, Stopped, args::Args, clock::Clock, entry::Status, env::Env, out::Out};

use crate::CliError;

const WAIT: Duration = Duration::from_millis(1);
const TIMER: &str = "blaze host-check: the native timer deadline";
const ADDRESS: &str = "blaze host-check: the native address-wait deadline";
const SUCCESS: &str = "blaze host-check ok";

/// A refusal of the native host check, before the success line is written.
#[derive(Debug)]
pub enum HostCheckError {
    NoEnvironment,
    Environment(bstd::env::NotAllowed),
    Sandboxed,
    Simulated,
    Stopped(Stopped),
    Wait(WaitError),
    Early { what: &'static str },
    Woken,
}

impl fmt::Display for HostCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostCheckError::NoEnvironment => f.write_str("blaze host-check: no environment capability to verify the native wait driver"),
            HostCheckError::Environment(error) => write!(f, "blaze host-check: {error}"),
            HostCheckError::Sandboxed => f.write_str("blaze host-check: __BLAZE_SANDBOXED is set; a sandbox's direct waits cannot certify the native host driver"),
            HostCheckError::Simulated => f.write_str("blaze host-check: a simulated world cannot certify the native host driver"),
            HostCheckError::Stopped(error) => write!(f, "blaze host-check: {error}"),
            HostCheckError::Wait(error) => write!(f, "blaze host-check: {error}"),
            HostCheckError::Early { what } => write!(f, "{what}: returned before its deadline"),
            HostCheckError::Woken => f.write_str("blaze host-check: an address wait with no waker returned ready instead of reaching its deadline"),
        }
    }
}

impl core::error::Error for HostCheckError {}

/// Capabilities extracted by the command dispatcher; this command needs no filesystem.
pub(crate) struct Run<'a> {
    pub cx: &'a Cx,
    pub args: &'a Args,
    pub env: Option<&'a Env>,
    pub clock: &'a Clock,
    pub out: &'a Out,
}

pub(crate) fn run(given: Run<'_>) -> Result<Status, CliError> {
    if given.args.get(2).is_some() {
        return Err(CliError::Usage("`blaze host-check` takes no arguments"));
    }
    let env = given.env.ok_or_else(|| CliError::HostCheck(HostCheckError::NoEnvironment))?;
    if env.get(&bstd::var!("__BLAZE_SANDBOXED")).map_err(|error| CliError::HostCheck(HostCheckError::Environment(error)))?.is_some() {
        return Err(CliError::HostCheck(HostCheckError::Sandboxed));
    }
    if given.cx.is_simulated() {
        return Err(CliError::HostCheck(HostCheckError::Simulated));
    }
    report(given.cx, given.out, &Native { cx: given.cx, clock: given.clock })
}

/// The two native operations, separated from the acceptance decision so a refused or
/// omitted operation can be injected without changing the process-global wait driver.
trait Waits: wait::Clock {
    fn timer(&self, deadline: Deadline) -> Result<(), HostCheckError>;
    fn address(&self, deadline: Deadline) -> Result<Waited<()>, HostCheckError>;
}

struct Native<'a> {
    cx: &'a Cx,
    clock: &'a Clock,
}

impl wait::Clock for Native<'_> {
    fn now(&self) -> Duration {
        self.clock.now().since_start()
    }
}

impl Waits for Native<'_> {
    fn timer(&self, deadline: Deadline) -> Result<(), HostCheckError> {
        let cx = self.cx.span(TIMER);
        cx.check().map_err(HostCheckError::Stopped)?;
        // Linux enters with_ring before reading the deadline: even a descheduled caller
        // must construct/register the ring, rather than certify it by an elapsed clock.
        wait::sleep_until(cx.name(), deadline, self).map_err(HostCheckError::Wait)
    }

    fn address(&self, deadline: Deadline) -> Result<Waited<()>, HostCheckError> {
        let cx = self.cx.span(ADDRESS);
        cx.check().map_err(HostCheckError::Stopped)?;
        // No token, waker, or other thread can turn this into the parker's ready fast path.
        wait::Parker::new().park(cx.name(), Some(deadline), self).map_err(HostCheckError::Wait)
    }
}

fn checked(waits: &impl Waits) -> Result<(), HostCheckError> {
    let timer = Deadline::after(waits.now(), WAIT);
    waits.timer(timer)?;
    if !timer.passed(waits.now()) {
        return Err(HostCheckError::Early { what: TIMER });
    }
    let address = Deadline::after(waits.now(), WAIT);
    if waits.address(address)? != Waited::Deadline {
        return Err(HostCheckError::Woken);
    }
    if !address.passed(waits.now()) {
        return Err(HostCheckError::Early { what: ADDRESS });
    }
    Ok(())
}

fn report(cx: &Cx, out: &Out, waits: &impl Waits) -> Result<Status, CliError> {
    checked(waits).map_err(CliError::HostCheck)?;
    out.line(cx, format_args!("{SUCCESS}"))?;
    Ok(Status::OK)
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use bstd::{Io, io::{Limits, SimWorld}, mem::TASK_FRAME};

    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Fault {
        None,
        TimerRefused,
        AddressRefused,
        OmitTimer,
        OmitAddress,
        Wake,
    }

    struct Answers {
        now: Cell<Duration>,
        calls: Cell<u8>,
        fault: Fault,
    }

    impl wait::Clock for Answers {
        fn now(&self) -> Duration {
            self.now.get()
        }
    }

    impl Waits for Answers {
        fn timer(&self, deadline: Deadline) -> Result<(), HostCheckError> {
            self.calls.set(self.calls.get() + 1);
            match self.fault {
                Fault::TimerRefused => return Err(HostCheckError::Wait(WaitError::ran(TIMER, 17))),
                Fault::OmitTimer => {}
                _ => self.now.set(deadline.get()),
            }
            Ok(())
        }

        fn address(&self, deadline: Deadline) -> Result<Waited<()>, HostCheckError> {
            self.calls.set(self.calls.get() + 1);
            match self.fault {
                Fault::AddressRefused => return Err(HostCheckError::Wait(WaitError::ran(ADDRESS, 19))),
                Fault::OmitAddress => {}
                _ => self.now.set(deadline.get()),
            }
            Ok(match self.fault {
                Fault::Wake => Waited::Ready(()),
                _ => Waited::Deadline,
            })
        }
    }

    /// The invariant: the success marker is written only after both native waits reach
    /// their deadlines without refusal; an omitted operation cannot certify a host.
    #[test]
    fn the_oracle_catches_refused_or_omitted_native_waits() {
        for fault in [Fault::None, Fault::TimerRefused, Fault::AddressRefused, Fault::OmitTimer, Fault::OmitAddress, Fault::Wake] {
            let io = Io::simulated(SimWorld::new(73, Limits::USUAL));
            let cx = io.cx(bstd::test::BUDGET, TASK_FRAME).expect("context");
            let out = io.need_out().expect("output");
            let waits = Answers { now: Cell::new(Duration::ZERO), calls: Cell::new(0), fault };
            let result = report(&cx, &out, &waits);
            match fault {
                Fault::None => {
                    assert_eq!(result.expect("both waits completed").0, 0);
                    assert_eq!(waits.calls.get(), 2);
                    assert!(io.script(|host| host.out.as_slice() == b"blaze host-check ok\n").expect("simulated output"));
                }
                Fault::TimerRefused | Fault::AddressRefused => {
                    assert_refused!(result, CliError::HostCheck(HostCheckError::Wait(_)), "refused wait");
                    assert!(io.script(|host| host.out.is_empty()).expect("simulated output"));
                }
                Fault::OmitTimer | Fault::OmitAddress => {
                    assert_refused!(result, CliError::HostCheck(HostCheckError::Early { .. }), "omitted wait");
                    assert!(io.script(|host| host.out.is_empty()).expect("simulated output"));
                }
                Fault::Wake => {
                    assert_refused!(result, CliError::HostCheck(HostCheckError::Woken), "unexpected wake");
                    assert!(io.script(|host| host.out.is_empty()).expect("simulated output"));
                }
            }
        }
    }

    /// The command cannot report a sandbox's direct driver or a simulation as native, and
    /// cannot silently accept a flag that skips the check. No real wait runs in these cases.
    #[test]
    fn host_check_refuses_arguments_sandbox_marks_and_simulation() {
        for (extra, mark) in [(Some("--skip"), None), (None, Some("1")), (None, Some("")), (None, None)] {
            let mut world = SimWorld::new(74, Limits::USUAL);
            world.args.extend(["blaze".into(), "host-check".into()]);
            if let Some(extra) = extra {
                world.args.push(extra.into());
            }
            if let Some(mark) = mark {
                world.env.push(("__BLAZE_SANDBOXED".into(), mark.into()));
            }
            let io = Io::simulated(world);
            let cx = io.cx(bstd::test::BUDGET, TASK_FRAME).expect("context");
            let args = io.need_args().expect("args");
            let env = io.need_env().expect("env");
            let clock = io.need_clock().expect("clock");
            let out = io.need_out().expect("output");
            let result = run(Run { cx: &cx, args: &args, env: Some(&env), clock: &clock, out: &out });
            match (extra, mark) {
                (Some(_), _) => assert_refused!(result, CliError::Usage(_), "unexpected argument"),
                (None, Some(_)) => assert_refused!(result, CliError::HostCheck(HostCheckError::Sandboxed), "sandbox marker"),
                (None, None) => assert_refused!(result, CliError::HostCheck(HostCheckError::Simulated), "simulated host"),
            }
            assert!(io.script(|host| host.out.is_empty()).expect("simulated output"));
        }
    }
}
