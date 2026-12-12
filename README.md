# sa120-fan

A Linux TUI, CLI, and temperature-curve daemon for controlling Lenovo ThinkServer SA120 JBOD fans over SCSI Enclosure Services (SES).

> **Warning:** This software is experimental and has not yet been verified on real SA120 hardware. Misconfiguring cooling can overheat disks. Use it at your own risk. This project is not affiliated with or endorsed by Lenovo. “ThinkServer” is a Lenovo trademark.

## Why

The SA120 fans are loud, and the enclosure's fan-control path is SES. This tool reads enclosure health and temperature data and can request a fan speed through SES.

## How it works

It reads SES diagnostic pages 0x01 (Configuration), 0x02 (Enclosure Status), and 0x07 (Element Descriptor), and sends cooling-element control requests with SELECT, RQST ON, and speed code 1–7. Element layout is parsed from the configuration page; offsets are not hardcoded. Both enclosure services modules (ESMs) are handled.

## Requirements

- Linux and an HBA that exposes the SA120 to the host, with the `sg` driver loaded.
- Check that the enclosure is visible with `ls /sys/class/enclosure`, `lsscsi -g`, or `sa120-fan list`.
- If the HBA is PCI-passed-through to a VM, run `sa120-fan` inside that VM.
- `smartmontools` is optional and is used for drive temperatures.

## Install

Build a static Linux binary:

```sh
cargo build --release --target x86_64-unknown-linux-musl
```

Copy `target/x86_64-unknown-linux-musl/release/sa120-fan` to `/usr/local/bin/sa120-fan`, copy `assets/systemd/sa120-fan.service` to `/etc/systemd/system/sa120-fan.service`, and copy `assets/sa120-fan.toml.example` to `/etc/sa120-fan.toml`. Edit the config as needed, then enable the daemon:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now sa120-fan.service
```

The unit runs as root so it can access the SCSI generic devices and request fan control. It includes a post-exit request for maximum fan speed.

## Usage

By default, commands select all discovered SA120 enclosures. Use `--dev /dev/sgN` to select specific devices; `--any-ses` permits a non-SA120 SES device only when explicitly selected with `--dev`.

- `sa120-fan list` lists SES devices and identifies SA120s.
- `sa120-fan status` reports enclosure health and temperatures. `--json` emits JSON; `--drives` adds SMART drive temperatures. Exit code 2 indicates reported enclosure faults; device read/selection failures also produce a nonzero result.
- `sa120-fan set 1` through `sa120-fan set 7`, or `sa120-fan set min` / `sa120-fan set max`, requests a speed. `--wait SECS` waits for fan readback. If the daemon holds its lock, `set` writes a 30-minute daemon override; `--force` sends directly instead.
- `sa120-fan override set CODE --minutes MINUTES` writes a timed daemon override, and `sa120-fan override clear` removes it.
- `sa120-fan dump <page>` prints a raw diagnostic page; `--out FILE` saves a single-device page, or names files in an output directory for multiple devices. For example, `sa120-fan dump 0x01 --out page01.bin`.
- `sa120-fan tui` opens the interactive view. Keys: `1`–`7` request that code; `m`/`n` request max/min; `+`/`-` adjust override duration by 15 minutes; `c` clears the override; `r` refreshes; `d` toggles drive temperatures when enabled with `--drives`; arrows or Tab switch ESM; `q` or Esc quits.
- `sa120-fan daemon -c /etc/sa120-fan.toml` runs automatic control.

## Daemon behavior

The daemon starts by requesting code 7 and stays there until its first healthy telemetry tick. It follows the configured temperature curve, steps up at thresholds, and steps down one code only after temperatures remain below the threshold by the hysteresis margin for `down_delay_ticks`. Missing or degraded telemetry blocks step-down. Degraded telemetry includes missing SES sensors, fan readback mismatch, and stale or incomplete enabled drive telemetry.

Failsafe code 7 is requested for critical temperature, enclosure critical/unrecoverable status, configured fan failure, or reaching `max_read_failures`. On shutdown, it requests code 7 if the last tick was unhealthy; otherwise it uses `failsafe.on_exit` (default 7). It verifies fan readback for up to 10 seconds. If the daemon crashes, aborts, or fails shutdown verification, the systemd unit forces max speed (`ExecStopPost`, skipped on a clean stop).

Send SIGHUP (or run `systemctl reload sa120-fan`) to reload configuration. A changed `devices` list requires a daemon restart. Timed overrides are stored as JSON in `/run/sa120-fan/override`; they are limited by `override.max_minutes`. The run directory must be owned by the daemon user and not writable by group or others; the override must be a regular file owned by that user, also not group/other-writable. The tool writes override files with mode 0600.

## Contributing SES dumps

Capture all three pages from the same enclosure generation and contribute them under `tests/fixtures`:

```sh
sa120-fan dump 0x01 --out sa120-sgN-page01.bin
sa120-fan dump 0x02 --out sa120-sgN-page02.bin
sa120-fan dump 0x07 --out sa120-sgN-page07.bin
```

Before sharing dumps, scrub serial numbers and SAS addresses. The enclosure logical identifier appears in descriptor bytes 4–11 of page 0x01; vendor-specific descriptor text can also contain identifying information. Page 0x07 contains element descriptor text, which may include identifying labels. Keep the complete page headers when preparing scrubbed fixtures.

## License

Licensed under either the MIT License or the Apache License, Version 2.0, at your option. Contributions are accepted under the same dual-license terms: by contributing, you agree that your contribution may be distributed under either license.
