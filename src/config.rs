use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub interval_secs: u64,
    pub devices: Vec<PathBuf>,
    pub curve: CurveConfig,
    pub drives: DrivesConfig,
    pub failsafe: FailsafeConfig,
    #[serde(rename = "override")]
    pub overrides: OverrideConfig,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CurveConfig {
    pub points: Vec<(f32, u8)>,
    pub hysteresis_c: f32,
    pub down_delay_ticks: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DrivesConfig {
    pub enabled: bool,
    pub weight_offset_c: f32,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FailsafeConfig {
    pub crit_c: f32,
    pub max_read_failures: u32,
    pub fan_fail: bool,
    pub on_exit: u8,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OverrideConfig {
    pub max_minutes: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_secs: 10,
            devices: Vec::new(),
            curve: CurveConfig::default(),
            drives: DrivesConfig::default(),
            failsafe: FailsafeConfig::default(),
            overrides: OverrideConfig::default(),
        }
    }
}

impl Default for CurveConfig {
    fn default() -> Self {
        Self {
            points: vec![
                (30.0, 1),
                (35.0, 2),
                (40.0, 3),
                (44.0, 4),
                (48.0, 5),
                (52.0, 6),
                (55.0, 7),
            ],
            hysteresis_c: 3.0,
            down_delay_ticks: 6,
        }
    }
}

impl Default for DrivesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            weight_offset_c: 0.0,
        }
    }
}

impl Default for FailsafeConfig {
    fn default() -> Self {
        Self {
            crit_c: 58.0,
            max_read_failures: 3,
            fan_fail: true,
            on_exit: 7,
        }
    }
}

impl Default for OverrideConfig {
    fn default() -> Self {
        Self { max_minutes: 240 }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let contents =
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&contents).with_context(|| format!("invalid config {}", path.display()))
    }

    pub fn parse(contents: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(contents)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.interval_secs > 0, "interval_secs must be positive");
        ensure!(
            !self.curve.points.is_empty(),
            "curve.points must contain at least one point"
        );
        for (index, &(temp, code)) in self.curve.points.iter().enumerate() {
            ensure!(
                temp.is_finite(),
                "curve.points[{index}] temperature must be finite"
            );
            ensure!(
                (1..=7).contains(&code),
                "curve.points[{index}] code must be in 1..=7"
            );
        }
        for (&(previous_temp, previous_code), &(temp, code)) in self
            .curve
            .points
            .iter()
            .zip(self.curve.points.iter().skip(1))
        {
            ensure!(
                temp > previous_temp,
                "curve.points temperatures must be strictly increasing"
            );
            ensure!(
                code >= previous_code,
                "curve.points codes must be non-decreasing"
            );
        }
        ensure!(
            self.curve.hysteresis_c.is_finite() && self.curve.hysteresis_c >= 0.0,
            "curve.hysteresis_c must be finite and non-negative"
        );
        ensure!(
            self.drives.weight_offset_c.is_finite(),
            "drives.weight_offset_c must be finite"
        );
        ensure!(
            self.failsafe.crit_c.is_finite(),
            "failsafe.crit_c must be finite"
        );
        ensure!(
            self.failsafe.max_read_failures > 0,
            "failsafe.max_read_failures must be positive"
        );
        ensure!(
            (1..=7).contains(&self.failsafe.on_exit),
            "failsafe.on_exit must be in 1..=7"
        );
        ensure!(
            self.overrides.max_minutes > 0,
            "override.max_minutes must be positive"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_defaults_and_accepts_partial_sections() {
        let cfg = Config::parse(
            "devices = [\"/dev/sg3\"]\n[curve]\npoints = [[30, 1], [35.5, 2], [45, 2]]\n[override]\nmax_minutes = 10",
        ).unwrap();
        assert_eq!(cfg.devices, [PathBuf::from("/dev/sg3")]);
        assert_eq!(cfg.interval_secs, 10);
        assert_eq!(cfg.curve.points, [(30.0, 1), (35.5, 2), (45.0, 2)]);
        assert_eq!(
            (cfg.curve.hysteresis_c, cfg.curve.down_delay_ticks),
            (3.0, 6)
        );
        assert!(cfg.drives.enabled);
        assert_eq!(cfg.failsafe.on_exit, 7);
        assert_eq!(cfg.overrides.max_minutes, 10);
    }

    #[test]
    fn rejects_invalid_config_with_field_context() {
        for (contents, expected) in [
            ("[curve]\npoints = []", "curve.points"),
            (
                "[curve]\npoints = [[30, 1], [30, 2]]",
                "strictly increasing",
            ),
            (
                "[curve]\npoints = [[32, 1], [30, 2]]",
                "strictly increasing",
            ),
            ("[curve]\npoints = [[30, 3], [32, 2]]", "non-decreasing"),
            ("[curve]\npoints = [[30, 0]]", "1..=7"),
            ("[curve]\npoints = [[30, 8]]", "1..=7"),
            ("interval_secs = 0", "interval_secs"),
            ("[curve]\nhysteresis_c = -1", "hysteresis_c"),
            ("[failsafe]\ncrit_c = nan", "crit_c"),
            ("[failsafe]\nmax_read_failures = 0", "max_read_failures"),
            ("[failsafe]\non_exit = 0", "on_exit"),
            ("[override]\nmax_minutes = 0", "max_minutes"),
        ] {
            let error = Config::parse(contents).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn example_config_is_valid_and_contains_all_defaults() {
        let cfg = Config::parse(include_str!("../assets/sa120-fan.toml.example")).unwrap();
        let defaults = Config::default();
        assert_eq!(cfg.interval_secs, defaults.interval_secs);
        assert_eq!(cfg.devices, defaults.devices);
        assert_eq!(cfg.curve, defaults.curve);
        assert_eq!(cfg.drives, defaults.drives);
        assert_eq!(cfg.failsafe.crit_c, defaults.failsafe.crit_c);
        assert_eq!(
            cfg.failsafe.max_read_failures,
            defaults.failsafe.max_read_failures
        );
        assert_eq!(cfg.failsafe.fan_fail, defaults.failsafe.fan_fail);
        assert_eq!(cfg.failsafe.on_exit, defaults.failsafe.on_exit);
        assert_eq!(cfg.overrides.max_minutes, defaults.overrides.max_minutes);
    }
}
