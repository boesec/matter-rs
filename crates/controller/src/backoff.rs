//! How long a controller waits before it tries to subscribe again.
//!
//! The schedule is the one of the Matter SDK (connectedhomeip), so that a device sees the same
//! behaviour from this controller as from the controllers it was tested against, and so that a
//! site whose devices all lost their subscriptions at once (a power cut, a router restart) is
//! not hit by every subscription at the same moment.
//!
//! # The schedule
//!
//! For the retry index `n` (the number of attempts already made since the subscription was
//! lost; the first attempt has index 0):
//!
//! - the longest wait is `Fibonacci(n) × 10 s` for `n <= 14`, and 5 538 s beyond that;
//! - the shortest wait is 30 % of the longest;
//! - the wait is the shortest wait plus a random number modulo the difference of the two, in
//!   whole milliseconds, so it is at least the shortest and below the longest;
//! - index 0 waits 0 ms and draws no random number: `Fibonacci(0)` is 0;
//! - a minimum the device asked for (with a busy response) is applied last: the wait is never
//!   shorter than it.
//!
//! # Source
//!
//! `ReadClient::ComputeTimeTillNextSubscription` in `src/app/ReadClient.cpp`, lines 119 to 146,
//! with the constants `CHIP_RESUBSCRIBE_MAX_RETRY_WAIT_INTERVAL_MS` (5 538 000, line 1386),
//! `CHIP_RESUBSCRIBE_MAX_FIBONACCI_STEP_INDEX` (14, line 1402),
//! `CHIP_RESUBSCRIBE_MIN_WAIT_TIME_INTERVAL_PERCENT_PER_STEP` (30, line 1415) and
//! `CHIP_RESUBSCRIBE_WAIT_TIME_MULTIPLIER_MS` (10 000, line 1429) of
//! `src/lib/core/CHIPConfig.h`, and `GetFibonacciForIndex` in
//! `src/lib/support/FibonacciUtils.cpp`, from line 33; all at revision
//! `7d9f8b4f6f545453845355e50f747ef0d9fa2531` of
//! <https://github.com/project-chip/connectedhomeip>. The retry counter there starts at 0 and
//! is incremented when the timer of a wait fires (`ReadClient::OnResubscribeTimerCallback`,
//! `ReadClient.cpp` line 1398), which is the index used here.

use core::time::Duration;

/// The factor between a Fibonacci number and the longest wait of its step, in milliseconds.
pub const WAIT_MULTIPLIER_MS: u32 = 10_000;

/// The last retry index whose longest wait follows the Fibonacci numbers.
pub const MAX_FIBONACCI_STEP: u32 = 14;

/// The longest wait of every retry index above [`MAX_FIBONACCI_STEP`], in milliseconds.
pub const MAX_WAIT_MS: u32 = 5_538_000;

/// The shortest wait of a step as a percentage of its longest wait.
pub const MIN_WAIT_PERCENT: u32 = 30;

/// A source of random numbers for the schedule.
///
/// The schedule needs spread, not secrecy, so any uniform source will do; tests pass a fixed
/// one. Every closure that returns `u32` is a source.
pub trait RandomSource {
    /// The next random number, uniform over all of `u32`.
    fn next_u32(&mut self) -> u32;
}

impl<F: FnMut() -> u32> RandomSource for F {
    fn next_u32(&mut self) -> u32 {
        self()
    }
}

/// The range the wait of one retry index is drawn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResubscribeWindow {
    /// The shortest wait.
    pub min: Duration,
    /// The bound of the wait: every wait is below it, except that both are zero for index 0.
    pub max: Duration,
}

/// The `index`-th Fibonacci number, with `Fibonacci(0) = 0` and `Fibonacci(1) = 1`.
const fn fibonacci(index: u32) -> u32 {
    let mut previous = 0_u32;
    let mut current = 1_u32;
    if index == 0 {
        return 0;
    }
    let mut step = 1;
    while step < index {
        let next = previous.saturating_add(current);
        previous = current;
        current = next;
        step += 1;
    }
    current
}

/// The shortest and the longest wait of the retry index `retry`, in milliseconds.
const fn window_ms(retry: u32) -> (u32, u32) {
    let max = if retry <= MAX_FIBONACCI_STEP {
        // At most Fibonacci(14) × 10 000 = 3 770 000, far below the range of `u32`.
        fibonacci(retry) * WAIT_MULTIPLIER_MS
    } else {
        MAX_WAIT_MS
    };
    // At most 30 × 5 538 000, which fits `u32` as it does in the SDK.
    (MIN_WAIT_PERCENT * max / 100, max)
}

/// The range the wait before the resubscription attempt with index `retry` is drawn from.
#[must_use]
pub fn resubscribe_window(retry: u32) -> ResubscribeWindow {
    let (min, max) = window_ms(retry);
    ResubscribeWindow {
        min: Duration::from_millis(u64::from(min)),
        max: Duration::from_millis(u64::from(max)),
    }
}

/// How long to wait before the resubscription attempt with index `retry`.
///
/// `retry` is the number of attempts already made since the subscription was lost. `random`
/// is asked for one number, except for index 0, whose wait is zero. `minimum` is the wait the
/// device asked for when it answered busy ([`Duration::ZERO`] when it did not); the result is
/// never shorter.
///
/// The function keeps no state: the caller counts the attempts and starts again at 0 when a
/// subscription is established.
#[must_use]
pub fn resubscribe_delay(
    retry: u32,
    random: &mut impl RandomSource,
    minimum: Duration,
) -> Duration {
    let (min, max) = window_ms(retry);
    let wait = if max == 0 {
        0
    } else {
        min + random.next_u32() % (max - min)
    };
    Duration::from_millis(u64::from(wait)).max(minimum)
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use proptest::prelude::*;

    use super::{
        MAX_FIBONACCI_STEP, MAX_WAIT_MS, MIN_WAIT_PERCENT, RandomSource, WAIT_MULTIPLIER_MS,
        fibonacci, resubscribe_delay, resubscribe_window,
    };

    /// The three fixed random numbers the reference table was computed for.
    const DRAWS: [u32; 3] = [0, u32::MAX, 0x1234_5678];

    /// Reference values for every retry index up to the cap, two beyond it and the largest
    /// index: the shortest and the longest wait, then the wait for each of [`DRAWS`], all in
    /// milliseconds.
    ///
    /// Derived from connectedhomeip's algorithm, not from the code under test: for index `n`,
    /// `max = Fibonacci(n) × 10 000` for `n <= 14` and `5 538 000` above, `min = 30 × max /
    /// 100` in integer arithmetic, `wait = min + draw % (max - min)`, and `0` when `max` is 0
    /// (`ReadClient::ComputeTimeTillNextSubscription`, `src/app/ReadClient.cpp:119-146`, and
    /// the constants at `src/lib/core/CHIPConfig.h:1386-1429`, revision
    /// `7d9f8b4f6f545453845355e50f747ef0d9fa2531`). The Fibonacci numbers behind the third
    /// column are 0, 1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377.
    const REFERENCE: [(u32, u64, u64, [u64; 3]); 19] = [
        (0, 0, 0, [0, 0, 0]),
        (1, 3_000, 10_000, [3_000, 8_295, 5_896]),
        (2, 3_000, 10_000, [3_000, 8_295, 5_896]),
        (3, 6_000, 20_000, [6_000, 11_295, 15_896]),
        (4, 9_000, 30_000, [9_000, 14_295, 25_896]),
        (5, 15_000, 50_000, [15_000, 27_295, 24_896]),
        (6, 24_000, 80_000, [24_000, 71_295, 75_896]),
        (7, 39_000, 130_000, [39_000, 79_295, 62_896]),
        (8, 63_000, 210_000, [63_000, 131_295, 163_896]),
        (9, 102_000, 340_000, [102_000, 121_295, 167_896]),
        (10, 165_000, 550_000, [165_000, 457_295, 279_896]),
        (11, 267_000, 890_000, [267_000, 272_295, 416_896]),
        (12, 432_000, 1_440_000, [432_000, 1_319_295, 1_435_896]),
        (13, 699_000, 2_330_000, [699_000, 1_243_295, 1_121_896]),
        (14, 1_131_000, 3_770_000, [1_131_000, 2_445_295, 3_065_896]),
        (15, 1_661_400, 5_538_000, [1_661_400, 5_232_495, 4_706_496]),
        (16, 1_661_400, 5_538_000, [1_661_400, 5_232_495, 4_706_496]),
        (17, 1_661_400, 5_538_000, [1_661_400, 5_232_495, 4_706_496]),
        (
            u32::MAX,
            1_661_400,
            5_538_000,
            [1_661_400, 5_232_495, 4_706_496],
        ),
    ];

    /// A random source that returns one fixed number and counts how often it is asked.
    struct Fixed {
        value: u32,
        asked: u32,
    }

    impl RandomSource for Fixed {
        fn next_u32(&mut self) -> u32 {
            self.asked += 1;
            self.value
        }
    }

    #[test]
    fn schedule_equals_the_reference_for_every_retry_index() {
        // Every index from 0 to the cap is in the table, in order, so none is skipped.
        for (position, (retry, ..)) in REFERENCE.iter().enumerate().take(18) {
            assert_eq!(u32::try_from(position), Ok(*retry));
        }
        assert!(
            REFERENCE
                .iter()
                .any(|(retry, ..)| *retry == MAX_FIBONACCI_STEP)
        );

        for (retry, min, max, waits) in REFERENCE {
            let window = resubscribe_window(retry);
            assert_eq!(
                window.min,
                Duration::from_millis(min),
                "min of index {retry}"
            );
            assert_eq!(
                window.max,
                Duration::from_millis(max),
                "max of index {retry}"
            );
            for (draw, wait) in DRAWS.into_iter().zip(waits) {
                let mut random = Fixed {
                    value: draw,
                    asked: 0,
                };
                assert_eq!(
                    resubscribe_delay(retry, &mut random, Duration::ZERO),
                    Duration::from_millis(wait),
                    "index {retry}, random number {draw:#X}"
                );
                assert_eq!(
                    random.asked,
                    u32::from(retry != 0),
                    "one random number per wait, none for index 0"
                );
            }
        }
    }

    #[test]
    fn constants_are_those_of_the_reference() {
        assert_eq!(WAIT_MULTIPLIER_MS, 10_000);
        assert_eq!(MAX_FIBONACCI_STEP, 14);
        assert_eq!(MAX_WAIT_MS, 5_538_000);
        assert_eq!(MIN_WAIT_PERCENT, 30);
        // The two conditions the reference puts on the cap: the step at the cap stays below
        // the longest wait, the step after it would exceed it.
        assert!(fibonacci(MAX_FIBONACCI_STEP) * WAIT_MULTIPLIER_MS < MAX_WAIT_MS);
        assert!(fibonacci(MAX_FIBONACCI_STEP + 1) * WAIT_MULTIPLIER_MS > MAX_WAIT_MS);
    }

    #[test]
    fn fibonacci_numbers_are_the_sequence() {
        let expected = [0, 1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610];
        for (index, number) in (0_u32..).zip(expected) {
            assert_eq!(fibonacci(index), number, "Fibonacci({index})");
        }
        assert_eq!(
            fibonacci(u32::from(u8::MAX)),
            u32::MAX,
            "saturates, never wraps"
        );
    }

    #[test]
    fn a_closure_is_a_random_source() {
        let mut next = 0_u32;
        let mut source = || {
            next += 1000;
            next
        };
        // Index 1: 3 000 ms plus the number modulo 7 000.
        assert_eq!(
            resubscribe_delay(1, &mut source, Duration::ZERO),
            Duration::from_millis(4000)
        );
        assert_eq!(
            resubscribe_delay(1, &mut source, Duration::ZERO),
            Duration::from_millis(5000)
        );
    }

    #[test]
    fn the_minimum_a_device_asked_for_is_a_floor_not_an_addition() {
        let mut random = Fixed { value: 0, asked: 0 };
        // Index 0 waits 0 ms on its own.
        assert_eq!(
            resubscribe_delay(0, &mut random, Duration::from_millis(1500)),
            Duration::from_millis(1500)
        );
        // Index 3 waits 6 000 ms with this random number.
        assert_eq!(
            resubscribe_delay(3, &mut random, Duration::from_millis(1500)),
            Duration::from_millis(6000)
        );
        assert_eq!(
            resubscribe_delay(3, &mut random, Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }

    proptest! {
        /// For every index and every random number the wait lies in the window of the index,
        /// and the windows never shrink as the index grows.
        #[test]
        fn wait_lies_in_its_window(retry in any::<u32>(), draw in any::<u32>()) {
            let window = resubscribe_window(retry);
            let mut random = Fixed { value: draw, asked: 0 };
            let wait = resubscribe_delay(retry, &mut random, Duration::ZERO);
            prop_assert!(wait >= window.min);
            if retry == 0 {
                prop_assert_eq!(wait, Duration::ZERO);
            } else {
                prop_assert!(wait < window.max);
                prop_assert!(window.max <= Duration::from_millis(u64::from(MAX_WAIT_MS)));
                let earlier = resubscribe_window(retry - 1);
                prop_assert!(earlier.max <= window.max);
                prop_assert!(earlier.min <= window.min);
            }
        }
    }
}
