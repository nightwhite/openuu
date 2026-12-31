//! A time that goes on while this computer sleeps, and that nobody can set. `Instant` stands still in sleep and
//! the wall clock can be set, so neither tells how long a computer slept. The readings count from when the
//! computer started and go forward only.

use std::time::Duration;

/// The time since the computer started, sleep included.
pub(crate) fn now() -> Duration {
    platform::now()
}

/// Whether less than `span` has passed from `since` to `now` on this clock. A reading earlier than `since` has
/// not passed anything: the time kept with it is too old to trust.
pub(crate) fn fresh(since: Duration, now: Duration, span: Duration) -> bool {
    now.checked_sub(since).is_some_and(|age| age < span)
}

/// How long the computer slept over a stretch that the counting clock measured as `counted` and `Instant` as
/// `instant`: the counting clock goes on through sleep, `Instant` does not.
pub(crate) fn slept(counted: Duration, instant: Duration) -> Duration {
    counted.saturating_sub(instant)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod platform {
    use std::sync::OnceLock;
    use std::time::Duration;

    /// `mach_timebase_info_data_t`: ticks times `numer` over `denom` are nanoseconds.
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }

    fn timebase() -> &'static Timebase {
        static TIMEBASE: OnceLock<Timebase> = OnceLock::new();
        TIMEBASE.get_or_init(|| {
            let mut info = Timebase { numer: 1, denom: 1 };
            unsafe { mach_timebase_info(&mut info) };
            info
        })
    }

    pub(super) fn now() -> Duration {
        let ticks = u128::from(unsafe { mach_continuous_time() });
        let timebase = timebase();
        let nanos = ticks * u128::from(timebase.numer) / u128::from(timebase.denom.max(1));
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    target_pointer_width = "64"
))]
mod platform {
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    /// `struct timespec` with 64-bit fields, as on the 64-bit targets.
    #[repr(C)]
    struct Timespec {
        seconds: i64,
        nanos: i64,
    }

    /// The monotonic clock that counts sleep.
    const CLOCK_BOOTTIME: i32 = 7;

    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }

    pub(super) fn now() -> Duration {
        let mut time = Timespec {
            seconds: 0,
            nanos: 0,
        };
        // Where the clock cannot be read, sleep is not counted.
        if unsafe { clock_gettime(CLOCK_BOOTTIME, &mut time) } != 0 {
            static START: OnceLock<Instant> = OnceLock::new();
            return START.get_or_init(Instant::now).elapsed();
        }
        Duration::new(time.seconds.max(0) as u64, time.nanos.max(0) as u32)
    }
}

#[cfg(windows)]
mod platform {
    use std::time::Duration;

    use windows_sys::Win32::System::SystemInformation::GetTickCount64;

    pub(super) fn now() -> Duration {
        Duration::from_millis(unsafe { GetTickCount64() })
    }
}

// Elsewhere there is no clock that counts sleep here: the reading is monotonic and does not count sleep.
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    windows,
    all(
        any(target_os = "linux", target_os = "android"),
        target_pointer_width = "64"
    )
)))]
mod platform {
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    pub(super) fn now() -> Duration {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counting_clock_goes_on() {
        let (first, second) = (now(), now());
        assert!(second >= first);
    }

    #[test]
    fn a_span_is_fresh_for_less_than_its_length_on_this_clock() {
        let since = Duration::from_secs(100);
        assert!(fresh(
            since,
            since + Duration::from_secs(59),
            Duration::from_secs(60)
        ));
        assert!(!fresh(
            since,
            since + Duration::from_secs(60),
            Duration::from_secs(60)
        ));
        // A clock that went back has not passed anything.
        assert!(!fresh(
            since,
            since - Duration::from_secs(5),
            Duration::from_secs(60)
        ));
    }

    #[test]
    fn a_sleep_is_what_the_counting_clock_has_beyond_instant() {
        let secs = Duration::from_secs;
        assert_eq!(slept(secs(40), secs(10)), secs(30));
        assert_eq!(slept(secs(10), secs(40)), Duration::ZERO);
    }
}
