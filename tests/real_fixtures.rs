use anyhow::{Context, Result};
use sa120_fan::ses::{Config, Status, names};
use std::fs;
use std::path::Path;

#[test]
fn parses_captured_sa120_pages_when_present() -> Result<()> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for entry in fs::read_dir(&fixtures)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(prefix) = name
            .to_str()
            .and_then(|name| name.strip_suffix("-page01.bin"))
        else {
            continue;
        };
        let Some(number) = prefix.strip_prefix("sa120-sg") else {
            continue;
        };
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }

        let status_path = fixtures.join(format!("{prefix}-page02.bin"));
        let names_path = fixtures.join(format!("{prefix}-page07.bin"));
        if !status_path.try_exists()? || !names_path.try_exists()? {
            continue;
        }

        let config =
            Config::parse(&fs::read(entry.path())?).with_context(|| format!("{prefix} page 01"))?;
        let mut status = Status::parse(&config, &fs::read(status_path)?)
            .with_context(|| format!("{prefix} page 02"))?;
        names::apply(&mut status, &fs::read(names_path)?)
            .with_context(|| format!("{prefix} page 07"))?;
        assert!(status.fans().next().is_some(), "{prefix} has no fans");
        assert!(
            status.temps().next().is_some(),
            "{prefix} has no temperature sensors"
        );
    }
    Ok(())
}
