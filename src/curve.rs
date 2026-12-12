use crate::config::Config;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Override {
    pub code: u8,
    pub expires_at_unix: u64,
}

impl Override {
    pub(crate) fn active(self, now: u64) -> bool {
        (1..=7).contains(&self.code) && now < self.expires_at_unix
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TickInput {
    pub max_temp_c: Option<f32>,
    pub raw_max_temp_c: Option<f32>,
    pub degraded: bool,
    pub read_ok: bool,
    pub fan_fail: bool,
    pub crit: bool,
    pub override_request: Option<Override>,
    /// Unix seconds, in the same timebase as the override deadline.
    pub now: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Decision {
    pub code: u8,
    pub reason: Reason,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "details", rename_all = "snake_case")]
pub enum Reason {
    Curve,
    HoldingDown { remaining: u32 },
    Failsafe(Failsafe),
    Override { until: u64 },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failsafe {
    ReadFailures,
    FanFailure,
    EnclosureCritical,
    CriticalTemperature,
}

pub struct Controller {
    cfg: Config,
    current_code: u8,
    had_healthy_tick: bool,
    recovering: bool,
    cool_ticks: u32,
    read_failures: u32,
}

impl Controller {
    /// Accepts a validated configuration from `Config::load` or `Config::parse`.
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            current_code: 7,
            had_healthy_tick: false,
            recovering: false,
            cool_ticks: 0,
            read_failures: 0,
        }
    }

    pub(crate) fn config(&self) -> &Config {
        &self.cfg
    }

    pub(crate) fn reconfigure(&mut self, cfg: Config) {
        if self.cfg.curve != cfg.curve
            || self.cfg.drives != cfg.drives
            || self.cfg.devices != cfg.devices
            || self.cfg.failsafe.crit_c != cfg.failsafe.crit_c
        {
            self.cool_ticks = 0;
        }
        self.cfg = cfg;
    }

    pub fn tick(&mut self, input: TickInput) -> Decision {
        let temp = input.max_temp_c.filter(|temp| temp.is_finite());
        let read_ok = input.read_ok && temp.is_some();
        self.read_failures = if read_ok {
            0
        } else {
            self.read_failures.saturating_add(1)
        };

        let failsafe = if input
            .raw_max_temp_c
            .is_some_and(|temp| temp >= self.cfg.failsafe.crit_c)
        {
            Some(Failsafe::CriticalTemperature)
        } else if input.crit {
            Some(Failsafe::EnclosureCritical)
        } else if self.cfg.failsafe.fan_fail && input.fan_fail {
            Some(Failsafe::FanFailure)
        } else if self.read_failures >= self.cfg.failsafe.max_read_failures {
            Some(Failsafe::ReadFailures)
        } else {
            None
        };
        if let Some(why) = failsafe {
            return self.trip_failsafe(why);
        }

        let healthy = read_ok && !input.degraded;
        let points = &self.cfg.curve.points;
        let curve_target = temp.map(|temp| {
            points
                .iter()
                .rev()
                .find(|&&(threshold, _)| temp >= threshold)
                .map_or(points[0].1, |&(_, code)| code)
        });
        if !self.had_healthy_tick {
            if let Some(target) = curve_target.filter(|_| healthy) {
                self.had_healthy_tick = true;
                self.recovering = false;
                return self.set_code(target, Reason::Curve);
            }
            return self.set_code(7, Reason::Curve);
        }

        // On bad telemetry, a manual request cannot mask a curve step-up.
        let request = input.override_request.filter(|request| {
            request.active(input.now)
                && (healthy || curve_target.is_none_or(|target| request.code >= target))
        });
        let current = self.current_code;
        let delay = self.cfg.curve.down_delay_ticks;
        let (target, reason) = if let Some(request) = request {
            (
                request.code,
                Reason::Override {
                    until: request.expires_at_unix,
                },
            )
        } else if let Some(target) = curve_target {
            (target, Reason::Curve)
        } else {
            let reason = if self.recovering {
                Reason::HoldingDown { remaining: delay }
            } else {
                Reason::Curve
            };
            return self.set_code(current, reason);
        };
        if target >= current || (healthy && request.is_some() && !self.recovering) {
            if healthy {
                self.recovering = false;
            }
            return self.set_code(target, reason);
        }
        // A skipped code uses the first threshold that reaches it. Codes above
        // the configured range use the critical-temperature threshold.
        let threshold = points
            .iter()
            .find(|&&(_, code)| code >= current)
            .map_or(self.cfg.failsafe.crit_c, |&(threshold, _)| threshold);
        if healthy && temp.is_some_and(|temp| temp < threshold - self.cfg.curve.hysteresis_c) {
            self.cool_ticks = self.cool_ticks.saturating_add(1);
            if self.cool_ticks >= delay {
                let code = current - 1;
                if code == target {
                    self.recovering = false;
                    return self.set_code(code, reason);
                }
                return self.set_code(code, Reason::Curve);
            }
        } else {
            self.cool_ticks = 0;
        }
        Decision {
            code: current,
            reason: Reason::HoldingDown {
                remaining: delay - self.cool_ticks,
            },
        }
    }

    pub(crate) fn had_healthy_tick(&self) -> bool {
        self.had_healthy_tick
    }

    pub(crate) fn trip_late_failsafe(
        &mut self,
        why: Failsafe,
        previously_healthy: bool,
    ) -> Decision {
        self.had_healthy_tick = previously_healthy;
        self.trip_failsafe(why)
    }

    pub(crate) fn trip_failsafe(&mut self, why: Failsafe) -> Decision {
        self.recovering = true;
        self.set_code(7, Reason::Failsafe(why))
    }

    pub(crate) fn hold_max(&mut self) -> Decision {
        self.recovering = true;
        self.set_code(7, Reason::Curve)
    }

    fn set_code(&mut self, code: u8, reason: Reason) -> Decision {
        self.current_code = code;
        self.cool_ticks = 0;
        Decision { code, reason }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn check(cfg: Config, cases: &[(TickInput, u8, Reason)]) {
        let mut controller = Controller::new(cfg);
        for (index, &(input, code, reason)) in cases.iter().enumerate() {
            assert_eq!(
                controller.tick(input),
                Decision { code, reason },
                "tick {index}"
            );
        }
    }

    fn sample(temp: f32) -> TickInput {
        TickInput {
            max_temp_c: Some(temp),
            raw_max_temp_c: Some(temp),
            degraded: false,
            read_ok: true,
            fan_fail: false,
            crit: false,
            override_request: None,
            now: 100,
        }
    }

    #[test]
    fn curve_steps_up_at_each_threshold() {
        use Reason::Curve;
        check(
            Config::default(),
            &[
                (sample(20.0), 1, Curve),
                (sample(30.0), 1, Curve),
                (sample(34.9), 1, Curve),
                (sample(35.0), 2, Curve),
                (sample(40.0), 3, Curve),
                (sample(44.0), 4, Curve),
                (sample(48.0), 5, Curve),
                (sample(52.0), 6, Curve),
                (sample(55.0), 7, Curve),
            ],
        );
        check(Config::default(), &[(sample(48.0), 5, Curve)]);
    }

    #[test]
    fn cooldown_uses_strict_hysteresis_and_restarts_for_each_code() {
        use Reason::{Curve, HoldingDown};
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 2;
        check(
            cfg,
            &[
                (sample(40.0), 3, Curve),
                (sample(37.0), 3, HoldingDown { remaining: 2 }),
                (sample(37.1), 3, HoldingDown { remaining: 2 }),
                (sample(32.0), 3, HoldingDown { remaining: 1 }),
                (sample(32.0), 2, Curve),
                (sample(32.0), 2, HoldingDown { remaining: 2 }),
                (sample(31.9), 2, HoldingDown { remaining: 1 }),
                (sample(31.9), 1, Curve),
            ],
        );
    }

    #[test]
    fn oscillating_around_a_point_does_not_flap() {
        use Reason::{Curve, HoldingDown};
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 2;
        check(
            cfg,
            &[
                (sample(39.9), 2, Curve),
                (sample(40.1), 3, Curve),
                (sample(39.9), 3, HoldingDown { remaining: 2 }),
                (sample(40.1), 3, Curve),
                (sample(39.9), 3, HoldingDown { remaining: 2 }),
                (sample(40.1), 3, Curve),
            ],
        );
    }

    #[test]
    fn custom_curve_handles_skipped_and_repeated_codes() {
        use Reason::{Curve, HoldingDown};
        let mut cfg = Config::default();
        cfg.curve.points = vec![(30.0, 1), (38.0, 3), (44.0, 3)];
        cfg.curve.down_delay_ticks = 1;
        check(
            cfg,
            &[
                (sample(44.0), 3, Curve),
                (sample(36.0), 3, HoldingDown { remaining: 1 }),
                (sample(35.0), 3, HoldingDown { remaining: 1 }),
                (sample(34.9), 2, Curve),
                (sample(34.9), 1, Curve),
                (
                    sample(58.0),
                    7,
                    Reason::Failsafe(Failsafe::CriticalTemperature),
                ),
                (sample(50.0), 6, Curve),
            ],
        );
    }

    #[test]
    fn failsafe_counts_consecutive_read_failures_and_recovers_one_code_at_a_time() {
        use Reason::{Curve, Failsafe as Safe, HoldingDown};
        let cool = sample(30.0);
        let failed = TickInput {
            read_ok: false,
            ..cool
        };
        let no_sensors = TickInput {
            max_temp_c: None,
            ..cool
        };
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 2;
        check(
            cfg,
            &[
                (cool, 1, Curve),
                (failed, 1, Curve),
                (no_sensors, 1, Curve),
                (cool, 1, Curve),
                (failed, 1, Curve),
                (no_sensors, 1, Curve),
                (failed, 7, Safe(Failsafe::ReadFailures)),
                (cool, 7, HoldingDown { remaining: 1 }),
                (no_sensors, 7, HoldingDown { remaining: 2 }),
                (cool, 7, HoldingDown { remaining: 1 }),
                (cool, 6, Curve),
            ],
        );
    }

    #[test]
    fn partial_reads_can_raise_speed_and_interrupt_cooldown() {
        use Reason::{Curve, HoldingDown};
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 2;
        let cool = sample(30.0);
        let incomplete = |temp| TickInput {
            read_ok: false,
            ..sample(temp)
        };
        check(
            cfg,
            &[
                (sample(40.0), 3, Curve),
                (cool, 3, HoldingDown { remaining: 1 }),
                (incomplete(30.0), 3, HoldingDown { remaining: 2 }),
                (cool, 3, HoldingDown { remaining: 1 }),
                (incomplete(48.0), 5, Curve),
            ],
        );
    }

    #[test]
    fn override_expires_at_its_deadline_and_resumes_the_curve() {
        use Reason::{Curve, HoldingDown};
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 2;
        let cool = sample(30.0);
        let override_request = Some(Override {
            code: 5,
            expires_at_unix: 200,
        });
        check(
            cfg,
            &[
                (cool, 1, Curve),
                (
                    TickInput {
                        override_request,
                        now: 199,
                        ..cool
                    },
                    5,
                    Reason::Override { until: 200 },
                ),
                (
                    TickInput {
                        override_request,
                        now: 200,
                        ..cool
                    },
                    5,
                    HoldingDown { remaining: 1 },
                ),
                (
                    TickInput {
                        override_request,
                        now: 201,
                        ..cool
                    },
                    4,
                    Curve,
                ),
            ],
        );
    }

    #[test]
    fn an_override_can_lower_the_speed_and_expiry_can_raise_it_immediately() {
        let warm = sample(48.0);
        let overridden = TickInput {
            override_request: Some(Override {
                code: 2,
                expires_at_unix: 200,
            }),
            ..warm
        };
        check(
            Config::default(),
            &[
                (warm, 5, Reason::Curve),
                (overridden, 2, Reason::Override { until: 200 }),
                (
                    TickInput {
                        now: 200,
                        ..overridden
                    },
                    5,
                    Reason::Curve,
                ),
            ],
        );
    }

    #[test]
    fn failsafe_beats_override_for_each_trigger() {
        let override_request = Some(Override {
            code: 2,
            expires_at_unix: 200,
        });
        let cool = TickInput {
            override_request,
            ..sample(30.0)
        };
        for (input, why) in [
            (
                TickInput {
                    fan_fail: true,
                    ..cool
                },
                Failsafe::FanFailure,
            ),
            (
                TickInput { crit: true, ..cool },
                Failsafe::EnclosureCritical,
            ),
            (
                TickInput {
                    max_temp_c: Some(58.0),
                    raw_max_temp_c: Some(58.0),
                    ..cool
                },
                Failsafe::CriticalTemperature,
            ),
            (
                TickInput {
                    read_ok: false,
                    ..cool
                },
                Failsafe::ReadFailures,
            ),
        ] {
            let mut cfg = Config::default();
            cfg.failsafe.max_read_failures = 1;
            check(
                cfg,
                &[
                    (sample(30.0), 1, Reason::Curve),
                    (cool, 2, Reason::Override { until: 200 }),
                    (input, 7, Reason::Failsafe(why)),
                ],
            );
        }
    }

    #[test]
    fn an_active_override_cannot_skip_cooldown_after_failsafe() {
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 2;
        let cool = TickInput {
            override_request: Some(Override {
                code: 5,
                expires_at_unix: 200,
            }),
            ..sample(30.0)
        };
        check(
            cfg,
            &[
                (sample(30.0), 1, Reason::Curve),
                (
                    TickInput { crit: true, ..cool },
                    7,
                    Reason::Failsafe(Failsafe::EnclosureCritical),
                ),
                (cool, 7, Reason::HoldingDown { remaining: 1 }),
                (cool, 6, Reason::Curve),
                (cool, 6, Reason::HoldingDown { remaining: 1 }),
                (cool, 5, Reason::Override { until: 200 }),
            ],
        );
    }

    #[test]
    fn fan_fault_policy_gates_only_fans() {
        let mut cfg = Config::default();
        cfg.failsafe.fan_fail = false;
        let faults = TickInput {
            fan_fail: true,
            crit: true,
            ..sample(30.0)
        };
        check(
            cfg,
            &[
                (
                    TickInput {
                        crit: false,
                        ..faults
                    },
                    1,
                    Reason::Curve,
                ),
                (faults, 7, Reason::Failsafe(Failsafe::EnclosureCritical)),
                (
                    TickInput {
                        max_temp_c: Some(58.0),
                        raw_max_temp_c: Some(58.0),
                        ..faults
                    },
                    7,
                    Reason::Failsafe(Failsafe::CriticalTemperature),
                ),
            ],
        );
    }

    #[test]
    fn an_unreadable_first_tick_starts_at_full_speed() {
        check(
            Config::default(),
            &[(
                TickInput {
                    max_temp_c: None,
                    ..sample(30.0)
                },
                7,
                Reason::Curve,
            )],
        );
    }

    #[test]
    fn startup_holds_max_until_a_healthy_tick_then_jumps_to_curve() {
        let override_request = Some(Override {
            code: 1,
            expires_at_unix: 200,
        });
        let cool = TickInput {
            override_request,
            ..sample(40.0)
        };
        let mut controller = Controller::new(Config::default());
        assert_eq!(
            controller
                .tick(TickInput {
                    read_ok: false,
                    ..cool
                })
                .code,
            7
        );
        assert_eq!(
            controller
                .tick(TickInput {
                    degraded: true,
                    ..cool
                })
                .code,
            7
        );
        assert_eq!(
            controller.tick(cool),
            Decision {
                code: 3,
                reason: Reason::Curve
            }
        );
    }

    #[test]
    fn failed_or_degraded_ticks_only_allow_raising_overrides() {
        let mut controller = Controller::new(Config::default());
        assert_eq!(controller.tick(sample(40.0)).code, 3);
        for (read_ok, degraded) in [(false, false), (true, true)] {
            let cool = TickInput {
                read_ok,
                degraded,
                ..sample(30.0)
            };
            let with_override = |code| TickInput {
                override_request: Some(Override {
                    code,
                    expires_at_unix: 200,
                }),
                ..cool
            };
            let current = if read_ok { 4 } else { 3 };
            assert_eq!(controller.tick(with_override(1)).code, current);
            assert_eq!(
                controller.tick(with_override(current + 1)).code,
                current + 1
            );
        }
    }
}
