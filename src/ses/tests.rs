use super::test_util::{
    FakeTransport, GEN, OK, RecvOutcome, SendOutcome, config_page, names_page, page, set_length,
    status_page,
};
use super::*;
use crate::sg::{Sense, SgError};

fn transport() -> FakeTransport {
    FakeTransport::new([
        (0x01, config_page(&[(0, &[(0x03, 2, "Cooling")])])),
        (0x02, status_page(0, &[OK; 3])),
    ])
}

#[test]
fn parses_primary_and_secondary_enclosures() {
    let data = config_page(&[
        (0, &[(0x03, 4, "Fan bank"), (0x04, 3, "")]),
        (2, &[(0x18, 1, "Expander"), (0xfe, 0, "Vendor")]),
    ]);
    let config = Config::parse(&data).unwrap();

    assert_eq!(config.generation, GEN);
    assert_eq!(config.enclosures.len(), 2);
    assert_eq!(config.enclosures[0].subenc_id, 0);
    assert_eq!(config.enclosures[1].subenc_id, 2);
    for enclosure in &config.enclosures {
        assert_eq!(enclosure.type_header_count, 2);
        assert_eq!(enclosure.vendor.as_deref(), Some("LENOVO"));
        assert_eq!(enclosure.product.as_deref(), Some("ThinkServerSA120"));
        assert_eq!(enclosure.rev.as_deref(), Some("1.00"));
    }
    let types: Vec<_> = config
        .types
        .iter()
        .map(|header| {
            (
                header.elem_type,
                header.possible,
                header.subenc_id,
                header.text.as_str(),
            )
        })
        .collect();
    assert_eq!(
        types,
        [
            (ElementType::Cooling, 4, 0, "Fan bank"),
            (ElementType::TempSensor, 3, 0, ""),
            (ElementType::SasExpander, 1, 2, "Expander"),
            (ElementType::Other(0xfe), 0, 2, "Vendor"),
        ]
    );
}

#[test]
fn enclosure_descriptors_require_at_least_36_body_bytes() {
    for length in [0, 35, 36, 37, 253, 255] {
        let mut data = page(0x01, 0, GEN);
        data.extend([0, 0, 1, length]);
        data.extend(vec![0; usize::from(length)]);
        data.extend([0x03, 1, 0, 0]);
        set_length(&mut data);
        if length < 36 {
            assert!(Config::parse(&data).is_err(), "accepted length {length}");
        } else {
            let config = Config::parse(&data).unwrap();
            assert_eq!(config.types[0].elem_type, ElementType::Cooling);
        }
    }
}

#[test]
fn config_accepts_only_zero_padding_after_type_texts() {
    let mut data = config_page(&[(0, &[(0x03, 1, "Fan")])]);
    let config = Config::parse(&data).unwrap();
    data.extend([0, 0, 0]);
    set_length(&mut data);
    assert_eq!(Config::parse(&data).unwrap(), config);

    *data.last_mut().unwrap() = 1;
    assert!(Config::parse(&data).is_err());
}

#[test]
fn config_type_text_is_lossy_utf8_with_nuls_removed() {
    let mut data = config_page(&[(0, &[(0x03, 1, "\0F\0a\0n?")])]);
    *data.last_mut().unwrap() = 0xff;
    assert_eq!(Config::parse(&data).unwrap().types[0].text, "Fan\u{fffd}");
}

#[test]
fn status_decodes_each_kind_and_keeps_individual_indices() {
    let config = Config::parse(&config_page(&[
        (0, &[(0x03, 1, ""), (0x04, 2, ""), (0x02, 1, "")]),
        (
            3,
            &[(0x12, 1, ""), (0x17, 1, ""), (0x01, 1, ""), (0x0e, 1, "")],
        ),
    ]))
    .unwrap();
    let high_rpm_units = 0x07ff_u16;
    let [rpm_hi, rpm_lo] = high_rpm_units.to_be_bytes();
    let [volt_hi, volt_lo] = (-1234_i16).to_be_bytes();
    let raw = [0x08, 0x12, 0x34, 0x56];
    let status = Status::parse(
        &config,
        &status_page(
            0x1f,
            &[
                OK,
                [0x72, 0x80 | rpm_hi, rpm_lo, 0xf7],
                [1, 0, 255, 0],
                [1, 0xc0, 0, 0x0f],
                [1, 0, 57, 0],
                OK,
                [3, 0x80, 0x0e, 0xff],
                OK,
                [1, 0x0f, volt_hi, volt_lo],
                OK,
                [5, 0, 0, 0xff],
                OK,
                [6, 0, 0, 0],
                OK,
                raw,
            ],
        ),
    )
    .unwrap();

    assert_eq!(
        status.flags,
        StatusFlags {
            invop: true,
            info: true,
            non_crit: true,
            crit: true,
            unrecov: true,
        }
    );
    let fan = status.fans().next().unwrap();
    assert_eq!(
        (
            fan.type_index,
            fan.subenc_id,
            fan.index_in_type,
            fan.overall
        ),
        (0, 0, 0, false)
    );
    assert_eq!(fan.status_code, StatusCode::Critical);
    assert!(fan.prdfail && fan.disabled && fan.swap);
    assert_eq!(
        fan.kind,
        ElementKind::Cooling {
            rpm: u32::from(high_rpm_units) * 10,
            ident: true,
            hot_swap: true,
            fail: true,
            requested_on: true,
            off: true,
            actual_code: 7,
        }
    );
    assert_eq!(status.fans().count(), 1);
    assert!(status.any_fan_fail());

    let temps: Vec<_> = status.temps().collect();
    assert_eq!(temps.len(), 2);
    assert_eq!(temps[1].index_in_type, 1);
    assert_eq!(
        temps[0].kind,
        ElementKind::TempSensor {
            temp_c: None,
            ident: true,
            fail: true,
            ot_failure: true,
            ot_warning: true,
            ut_failure: true,
            ut_warning: true,
        }
    );
    assert_eq!(status.max_temp_c(), Some(37));
    assert_eq!(status.psus().count(), 1);
    assert_eq!(
        status.psus().next().unwrap().kind,
        ElementKind::PowerSupply {
            ident: true,
            dc_over_volt: true,
            dc_under_volt: true,
            dc_over_current: true,
            hot_swap: true,
            fail: true,
            requested_on: true,
            off: true,
            overtemp_fail: true,
            temp_warn: true,
            ac_fail: true,
            dc_fail: true,
        }
    );

    let volt = status.volts().next().unwrap();
    assert_eq!(status.volts().count(), 1);
    assert_eq!((volt.type_index, volt.subenc_id), (3, 3));
    assert_eq!(
        volt.kind,
        ElementKind::VoltageSensor {
            volts: -12.34,
            warn_over: true,
            warn_under: true,
            crit_over: true,
            crit_under: true,
        }
    );
    let slots: Vec<_> = status
        .slots()
        .map(|slot| (slot.status_code, &slot.kind))
        .collect();
    assert_eq!(
        slots,
        [
            (
                StatusCode::NotInstalled,
                &ElementKind::Slot {
                    occupancy: Occupancy::Absent,
                    fault_sensed: true,
                }
            ),
            (
                StatusCode::Unknown,
                &ElementKind::Slot {
                    occupancy: Occupancy::Unknown,
                    fault_sensed: false,
                }
            ),
        ]
    );
    let enclosure = status.elements.last().unwrap();
    assert_eq!(enclosure.status_code, StatusCode::NoAccessAllowed);
    assert_eq!(enclosure.kind, ElementKind::Raw(raw));
}

#[test]
fn cooling_speed_factors_are_decoded_in_status_and_apply_report() {
    let mut transport = FakeTransport::new([
        (0x01, config_page(&[(0, &[(0x03, 4, "")])])),
        (
            0x02,
            status_page(
                0,
                &[
                    OK,
                    [1, 0x03, 0x20, 0x27],
                    [1, 0x0b, 0x20, 0x27],
                    [1, 0x13, 0x20, 0x27],
                    [1, 0x1b, 0x20, 0x27],
                ],
            ),
        ),
    ]);
    let expected = [(7, 8_000_u32), (7, 28_480), (7, 80_000), (7, 0)];
    let status = read_all(&mut transport).unwrap();
    let decoded: Vec<_> = status
        .fans()
        .map(|fan| match fan.kind {
            ElementKind::Cooling {
                actual_code, rpm, ..
            } => (actual_code, rpm),
            other => panic!("expected cooling element, got {other:?}"),
        })
        .collect();
    assert_eq!(decoded, expected);

    let report = apply_speed(&mut transport, 7, ApplyOptions::default()).unwrap();
    let reported: Vec<_> = report
        .fans
        .iter()
        .map(|fan| (fan.actual_code, fan.rpm))
        .collect();
    assert_eq!(reported, expected);
}

#[test]
fn slot_count_includes_only_known_present_individuals() {
    let config = Config::parse(&config_page(&[(0, &[(0x01, 3, ""), (0x17, 3, "")])])).unwrap();
    let status = Status::parse(
        &config,
        &status_page(
            0,
            &[
                OK,
                [0, 0, 0, 0],
                OK,
                [5, 0, 0, 0],
                OK,
                [6, 0, 0, 0],
                [7, 0, 0, 0],
                [2, 0, 0, 0],
            ],
        ),
    )
    .unwrap();
    let occupancy: Vec<_> = status
        .slots()
        .map(|slot| match slot.kind {
            ElementKind::Slot { occupancy, .. } => occupancy,
            other => panic!("expected slot element, got {other:?}"),
        })
        .collect();

    use Occupancy::{Absent, Present, Unknown};
    assert_eq!(
        occupancy,
        [Unknown, Present, Absent, Unknown, Unknown, Present]
    );
    assert_eq!(status.occupied_count(), 2);
}

#[test]
fn length_fields_and_status_layout_must_match() {
    let config = Config::parse(&config_page(&[(0, &[(0x03, 1, "")])])).unwrap();
    let mut status = status_page(0, &[OK; 2]);
    status.push(0);
    assert!(Status::parse(&config, &status).is_err());
    set_length(&mut status);
    assert!(Status::parse(&config, &status).is_err());
    assert!(Status::parse(&config, &status_page(0, &[OK])).is_err());
    assert!(Status::parse(&config, &status_page(0, &[OK; 3])).is_err());
}

#[test]
fn every_truncated_prefix_returns_an_error() {
    let config_data = config_page(&[(0, &[(0x03, 1, "Cooling"), (0x04, 1, "Temps")])]);
    let config = Config::parse(&config_data).unwrap();
    let status_data = status_page(0, &[OK; 4]);
    let mut status = Status::parse(&config, &status_data).unwrap();
    let labels_data = names_page(&["Fans", "Fan A", "Temps", "Sensor A"]);

    fn check_prefixes(page: &[u8], mut parse: impl FnMut(&[u8]) -> anyhow::Result<()>) {
        for end in 0..page.len() {
            assert!(
                parse(&page[..end]).is_err(),
                "accepted prefix of {end} bytes"
            );
            if end >= 8 {
                let mut prefix = page[..end].to_vec();
                set_length(&mut prefix);
                assert!(
                    parse(&prefix).is_err(),
                    "accepted reframed prefix of {end} bytes"
                );
            }
        }
    }

    check_prefixes(&config_data, |page| Config::parse(page).map(drop));
    check_prefixes(&status_data, |page| Status::parse(&config, page).map(drop));
    check_prefixes(&labels_data, |page| names::apply(&mut status, page));
    assert_eq!(
        status.fans().next().unwrap().label.as_deref(),
        Some("Fan 1")
    );
}

#[test]
fn cooling_control_page_is_byte_exact() {
    let data = config_page(&[(
        0,
        &[
            (0x17, 12, ""),
            (0x02, 2, ""),
            (0x03, 4, ""),
            (0x04, 3, ""),
            (0x0e, 1, ""),
        ],
    )]);
    let mut transport = FakeTransport::new([(0x01, data), (0x02, status_page(0x0f, &[OK; 27]))]);
    let snapshot = Snapshot::read(&mut transport).unwrap();
    let mut expected = page(0x02, 0, GEN);
    expected.extend([0; 17 * 4]);
    expected.extend([0x80, 0, 0, 0x27].repeat(4));
    expected.extend([0; 6 * 4]);
    set_length(&mut expected);
    assert_eq!(build_cooling_control(&snapshot, 7).unwrap(), expected);
    assert!(build_cooling_control(&snapshot, 0).is_err());
    assert!(build_cooling_control(&snapshot, 8).is_err());
}

#[test]
fn apply_retries_if_the_generation_changes_before_send() {
    let mut transport = transport();
    transport
        .send_outcomes
        .push_back(SendOutcome::BumpBeforeSend);
    transport.reflect_speed = true;

    let report = apply_speed(&mut transport, 6, ApplyOptions::default()).unwrap();

    assert_eq!(transport.received, [1, 2, 1, 1, 2, 1, 2]);
    assert_eq!(transport.sent.len(), 2);
    assert_eq!(transport.sent[0][4..8], GEN.to_be_bytes());
    assert_eq!(transport.sent[1][4..8], (GEN + 1).to_be_bytes());
    assert_eq!(report.requested_code, 6);
    assert_eq!(report.attempts, 2);
    assert_eq!(report.fans.len(), 2);
    for fan in report.fans {
        assert_eq!((fan.actual_code, fan.rpm), (6, 6000));
    }
}

#[test]
fn apply_retries_if_readback_has_a_new_generation() {
    let mut transport = transport();
    transport
        .send_outcomes
        .push_back(SendOutcome::BumpAfterSend);

    let report = apply_speed(&mut transport, 5, ApplyOptions::default()).unwrap();

    assert_eq!(report.attempts, 2);
    assert_eq!(transport.sent[1][4..8], (GEN + 1).to_be_bytes());
    assert_eq!(report.fans[0].actual_code, 0);
}

#[test]
fn apply_errors_after_three_failed_sends() {
    let mut transport = transport();
    transport
        .send_outcomes
        .extend([SendOutcome::CheckCondition; 4]);

    let error = apply_speed(&mut transport, 1, ApplyOptions::default()).unwrap_err();

    assert!(format!("{error:#}").contains("CHECK CONDITION"));
    assert_eq!(transport.sent.len(), 3);
    assert_eq!(transport.received, [1, 2, 1, 1, 2, 1, 1, 2, 1]);
}

#[test]
fn apply_retries_if_status_reports_a_rejected_control_page() {
    let mut transport = transport();
    transport
        .send_outcomes
        .push_back(SendOutcome::InvalidOperation);
    transport.reflect_speed = true;

    let report = apply_speed(&mut transport, 4, ApplyOptions::default()).unwrap();

    assert_eq!(report.attempts, 2);
    assert_eq!(report.fans[0].actual_code, 4);
    assert_eq!(transport.sent.len(), 2);
    assert_eq!(transport.received, [1, 2, 1, 2, 1, 2, 1, 2]);
}

fn check_condition(sense: Option<(u8, u8, u8)>) -> RecvOutcome {
    RecvOutcome::Error(SgError::ScsiStatus {
        status: 0x02,
        sense: sense.map(|(key, asc, ascq)| Sense {
            response_code: 0x72,
            key,
            asc: Some(asc),
            ascq: Some(ascq),
        }),
        host_status: 0,
        driver_status: 0,
        resid: 0,
    })
}

#[test]
fn apply_restarts_from_config_after_check_condition_on_any_required_read() {
    for (page, skip, sense, expected_reads, sends) in [
        (1, 0, Some((6, 0x29, 4)), &[1, 1, 2, 1, 2][..], 1),
        (2, 0, Some((6, 0x3f, 0)), &[1, 2, 1, 2, 1, 2][..], 1),
        (1, 1, Some((5, 0x24, 0)), &[1, 2, 1, 1, 2, 1, 2][..], 1),
        (2, 1, None, &[1, 2, 1, 2, 1, 2, 1, 2][..], 2),
    ] {
        let mut transport = transport();
        transport.recv_outcomes.insert(
            page,
            std::iter::repeat_with(|| RecvOutcome::Current)
                .take(skip)
                .chain([check_condition(sense)])
                .collect(),
        );

        let report = apply_speed(&mut transport, 6, ApplyOptions::default()).unwrap();

        assert_eq!(report.attempts, 2);
        assert_eq!(transport.received, expected_reads);
        assert_eq!(transport.sent.len(), sends);
    }
}

#[test]
fn read_all_restarts_from_config_on_check_condition_and_bad_lengths() {
    let mut truncated = status_page(0, &[OK; 3]);
    truncated.pop();
    for failure in [
        check_condition(Some((6, 0x3f, 0))),
        RecvOutcome::Error(SgError::ShortPage {
            page: 2,
            expected: 24,
            actual: 20,
        }),
        RecvOutcome::Page(vec![0x02, 0, 0, 0]),
        RecvOutcome::Page(truncated),
        RecvOutcome::Page(status_page(0, &[OK; 2])),
    ] {
        let mut transport = transport();
        transport.recv_outcomes.insert(2, [failure].into());

        assert_eq!(read_all(&mut transport).unwrap().fans().count(), 2);
        assert_eq!(transport.received, [1, 2, 1, 2, 7]);
    }
}

#[test]
fn apply_restarts_after_short_readback_and_stops_after_three_attempts() {
    let mut transport = transport();
    transport.recv_outcomes.insert(
        2,
        (0..3)
            .flat_map(|_| {
                [
                    RecvOutcome::Current,
                    RecvOutcome::Error(SgError::ShortPage {
                        page: 2,
                        expected: 24,
                        actual: 20,
                    }),
                ]
            })
            .collect(),
    );

    let error = apply_speed(&mut transport, 6, ApplyOptions::default()).unwrap_err();

    assert!(error.is::<SgError>());
    assert_eq!(transport.received, [1, 2, 1, 2].repeat(3));
    assert_eq!(transport.sent.len(), 3);
}

#[test]
fn read_all_stops_after_three_check_conditions() {
    let mut transport = transport();
    transport
        .recv_outcomes
        .insert(2, (0..4).map(|_| check_condition(None)).collect());

    assert!(read_all(&mut transport).unwrap_err().is::<SgError>());
    assert_eq!(transport.received, [1, 2, 1, 2, 1, 2]);
}

#[test]
fn apply_discards_a_control_page_when_layout_changes_at_the_same_generation() {
    let old = config_page(&[(0, &[(0x03, 1, "Fan"), (0x02, 1, "PSU")])]);
    let new = config_page(&[(0, &[(0x02, 1, "PSU"), (0x03, 1, "Fan")])]);
    let mut transport = FakeTransport::new([(1, new), (2, status_page(0, &[OK; 4]))]);
    transport
        .recv_outcomes
        .insert(1, [RecvOutcome::Page(old)].into());
    transport.reflect_speed = true;

    let report = apply_speed(&mut transport, 6, ApplyOptions::default()).unwrap();

    assert_eq!(report.attempts, 2);
    assert_eq!(report.generation, GEN);
    assert_eq!(report.fans[0].type_index, 1);
    assert_eq!(transport.received, [1, 2, 1, 1, 2, 1, 2]);
    assert_eq!(transport.sent.len(), 1);
    assert_eq!(transport.sent[0][12..16], [0; 4]);
    assert_eq!(transport.sent[0][20..24], [0x80, 0, 0, 0x26]);
}

#[test]
fn apply_compares_raw_config_bytes_and_never_sends_after_three_changes() {
    let mut transport = transport();
    let current = &transport.pages[&1];
    let mut old = current.clone();
    old[12] ^= 1;
    assert_eq!(
        Config::parse(&old).unwrap(),
        Config::parse(current).unwrap()
    );
    transport.recv_outcomes.insert(
        1,
        (0..3)
            .flat_map(|_| [RecvOutcome::Page(old.clone()), RecvOutcome::Current])
            .collect(),
    );

    assert!(apply_speed(&mut transport, 6, ApplyOptions::default()).is_err());
    assert_eq!(transport.received, [1, 2, 1].repeat(3));
    assert!(transport.sent.is_empty());
}

#[test]
fn mismatched_required_pages_are_reread_and_never_used_for_control() {
    let mut transport = transport();
    transport.pages.get_mut(&0x02).unwrap()[4..8].copy_from_slice(&(GEN + 1).to_be_bytes());

    assert!(
        Snapshot::read(&mut transport)
            .unwrap_err()
            .is::<GenerationMismatch>()
    );
    transport.received.clear();
    assert!(apply_speed(&mut transport, 1, ApplyOptions::default()).is_err());
    assert!(transport.sent.is_empty());
    assert_eq!(transport.received, [1, 2, 1, 2, 1, 2]);
    transport.received.clear();
    assert!(read_all(&mut transport).is_err());
    assert_eq!(transport.received, [1, 2, 1, 2, 1, 2]);
}

#[test]
fn apply_requires_explicit_zero_opt_in_and_reports_unsettled_speeds() {
    let mut transport = transport();
    assert!(apply_speed(&mut transport, 0, ApplyOptions::default()).is_err());
    assert!(
        apply_speed(
            &mut transport,
            8,
            ApplyOptions {
                allow_stop: true,
                ..ApplyOptions::default()
            }
        )
        .is_err()
    );
    assert!(transport.sent.is_empty());
    assert!(transport.received.is_empty());

    apply_speed(
        &mut transport,
        0,
        ApplyOptions {
            allow_stop: true,
            ..ApplyOptions::default()
        },
    )
    .unwrap();
    assert_eq!(transport.sent[0][12..16], [0x80, 0, 0, 0x20]);

    let report = apply_speed(&mut transport, 7, ApplyOptions::default()).unwrap();
    assert_eq!(report.attempts, 1);
    assert_eq!(report.requested_code, 7);
    assert_eq!((report.fans[0].actual_code, report.fans[0].rpm), (0, 0));
}

#[test]
fn read_all_uses_element_descriptors_and_falls_back_for_blank_or_bad_pages() {
    let mut transport = transport();
    let labels: Vec<_> = read_all(&mut transport)
        .unwrap()
        .elements
        .into_iter()
        .map(|element| element.label)
        .collect();
    assert_eq!(
        labels,
        [
            Some("Fan 1".into()),
            Some("Fan 1".into()),
            Some("Fan 2".into())
        ]
    );

    let mut data = names_page(&["Cooling Group", " \0 Rear Fan \0 ", "  \0"]);
    transport.pages.insert(0x07, data.clone());
    let status = read_all(&mut transport).unwrap();
    assert_eq!(status.elements[0].label.as_deref(), Some("Cooling Group"));
    assert_eq!(status.elements[1].label.as_deref(), Some("Rear Fan"));
    assert_eq!(status.elements[2].label.as_deref(), Some("Fan 2"));

    data[4..8].copy_from_slice(&(GEN + 1).to_be_bytes());
    let malformed = names_page(&["Cooling Group", "Rear Fan"]);
    for page in [data, malformed] {
        transport.pages.insert(0x07, page);
        let status = read_all(&mut transport).unwrap();
        assert_eq!(status.elements[1].label.as_deref(), Some("Fan 1"));
    }
}

#[test]
fn cooling_guard_uses_fresh_status_for_every_send_and_reports_the_sent_code() {
    use std::cell::Cell;
    let config = config_page(&[(0, &[(3, 1, "Cooling")])]);
    let elements = [OK, [1, 0, 100, 0x21]];
    let mut transport = FakeTransport::new([(1, config), (2, status_page(0, &elements))]);
    transport.reflect_speed = true;
    transport
        .send_outcomes
        .push_back(SendOutcome::CheckCondition);
    transport.recv_outcomes.insert(
        2,
        [
            RecvOutcome::Current,
            RecvOutcome::Page(status_page(0x02, &elements)),
        ]
        .into(),
    );
    let calls = Cell::new(0);
    let guard = |status: &Status| {
        calls.set(calls.get() + 1);
        status.flags.crit.then_some(7)
    };
    let report = apply_speed(
        &mut transport,
        1,
        ApplyOptions {
            pre_send: Some(&guard),
            ..ApplyOptions::default()
        },
    )
    .unwrap();
    assert_eq!(calls.get(), 2);
    assert_eq!(
        transport
            .sent
            .iter()
            .map(|page| page[15] & 7)
            .collect::<Vec<_>>(),
        [1, 7]
    );
    assert_eq!(report.sent_code, 7);
    assert_eq!(report.fans[0].actual_code, 7);
}
