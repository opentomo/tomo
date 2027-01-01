use dicom_core::{DataElement, PrimitiveValue, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;

use super::mwl_mpps::{dicom_date_range_match, dicom_wildcard_match};
use super::pdu::{decode_dimse_object_bytes, encode_dimse_object_bytes, read_dimse_message};
use super::qr_scp::send_c_find_rsp;
use super::*;

#[test]
fn build_dimse_tls_acceptor_rejects_missing_and_empty_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_cfg = DimseTlsConfig {
        cert_path: dir.path().join("missing.crt"),
        key_path: dir.path().join("missing.key"),
        client_ca_path: None,
    };
    let err = match build_dimse_tls_acceptor(&missing_cfg) {
        Ok(_) => panic!("missing cert should fail"),
        Err(e) => e,
    };
    assert!(matches!(err, DimseError::Tls(_)), "unexpected error: {err}");

    let empty_crt = dir.path().join("empty.crt");
    let empty_key = dir.path().join("empty.key");
    std::fs::write(&empty_crt, b"not a pem cert").expect("write empty cert");
    std::fs::write(&empty_key, b"not a pem key").expect("write empty key");
    let empty_cfg = DimseTlsConfig {
        cert_path: empty_crt,
        key_path: empty_key,
        client_ca_path: None,
    };
    let err = match build_dimse_tls_acceptor(&empty_cfg) {
        Ok(_) => panic!("empty PEM cert chain should fail"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("no certificates found"),
        "got: {err}"
    );
}

#[test]
fn parse_move_destination_uri_handles_plain_tls_sni_and_ipv6() {
    assert_eq!(
        parse_move_destination_uri("pacs.example.org:11112").unwrap(),
        MoveDestinationTarget {
            address: "pacs.example.org:11112".to_string(),
            use_tls: false,
            tls_server_name: None,
        }
    );
    assert_eq!(
        parse_move_destination_uri("tls://pacs.example.org:2762").unwrap(),
        MoveDestinationTarget {
            address: "pacs.example.org:2762".to_string(),
            use_tls: true,
            tls_server_name: Some("pacs.example.org".to_string()),
        }
    );
    assert_eq!(
        parse_move_destination_uri("tls://[::1]:11112?sni=pacs.internal").unwrap(),
        MoveDestinationTarget {
            address: "[::1]:11112".to_string(),
            use_tls: true,
            tls_server_name: Some("pacs.internal".to_string()),
        }
    );
    for bad in [
        "",
        "http://pacs:80",
        "tls://pacs",
        "tls://pacs:0",
        "tls://pacs:11112?foo=bar",
        "tls://pacs:11112?sni=",
        "pacs.example.org:11112?sni=x",
    ] {
        assert!(
            parse_move_destination_uri(bad).is_err(),
            "expected rejection for {bad:?}"
        );
    }
}

#[tokio::test]
async fn mwl_c_find_scu_round_trip() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let scp_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let rq_pdu = read_pdu(&mut stream, 65_536).await.unwrap();
        assert_eq!(rq_pdu.pdu_type, PDU_ASSOCIATE_RQ);
        let rq = parse_associate_rq(&rq_pdu.payload).unwrap();
        assert_eq!(rq.called_ae, "RIS_MWL");
        assert_eq!(rq.calling_ae, "TOMO_GW");
        let pc = &rq.presentation_contexts[0];
        assert_eq!(pc.abstract_syntax, MODALITY_WORKLIST_FIND_UID);
        let ac = AssociateAc {
            protocol_version: 1,
            called_ae: rq.called_ae,
            calling_ae: rq.calling_ae,
            application_context: APPLICATION_CONTEXT_UID.to_string(),
            presentation_contexts: vec![AcceptedContext {
                id: pc.id,
                result: 0,
                transfer_syntax: Some("1.2.840.10008.1.2.1".to_string()),
            }],
            max_pdu_length: 65_536,
            impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
            impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
            role_selections: Vec::new(),
        };
        let ac_bytes = encode_associate_ac(&ac).unwrap();
        write_pdu(&mut stream, PDU_ASSOCIATE_AC, &ac_bytes)
            .await
            .unwrap();

        let cfg = DimseConfig::default();
        let (pc_id, cmd, ds_opt) = read_dimse_message(&mut stream, &cfg)
            .await
            .unwrap()
            .expect("C-FIND-RQ");
        assert_eq!(cmd.command_field, CMD_C_FIND_RQ);
        assert_eq!(cmd.affected_sop_class_uid, MODALITY_WORKLIST_FIND_UID);
        let q_bytes = ds_opt.expect("MWL query dataset");
        let q_obj =
            decode_dimse_object_bytes(MODALITY_WORKLIST_FIND_UID, "1.2.840.10008.1.2.1", &q_bytes)
                .unwrap();
        assert!(
            q_obj
                .element_opt(tags::QUERY_RETRIEVE_LEVEL)
                .unwrap()
                .is_none(),
            "MWL C-FIND identifier must not include QueryRetrieveLevel"
        );

        // Build one matching MWL response item.
        let mut sps_item = InMemDicomObject::new_empty();
        sps_item.put_element(DataElement::new(
            tags::MODALITY,
            VR::CS,
            PrimitiveValue::from("CT"),
        ));
        sps_item.put_element(DataElement::new(
            tags::SCHEDULED_STATION_AE_TITLE,
            VR::AE,
            PrimitiveValue::from("CT_01"),
        ));
        sps_item.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_START_DATE,
            VR::DA,
            PrimitiveValue::from("20261222"),
        ));
        sps_item.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_START_TIME,
            VR::TM,
            PrimitiveValue::from("093000"),
        ));
        sps_item.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_ID,
            VR::SH,
            PrimitiveValue::from("SPS-1"),
        ));
        sps_item.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_DESCRIPTION,
            VR::LO,
            PrimitiveValue::from("CT HEAD WO"),
        ));

        let mut match_obj = InMemDicomObject::new_empty();
        match_obj.put_element(DataElement::new(
            tags::PATIENT_ID,
            VR::LO,
            PrimitiveValue::from("PAT-001"),
        ));
        match_obj.put_element(DataElement::new(
            tags::PATIENT_NAME,
            VR::PN,
            PrimitiveValue::from("DOE^JANE"),
        ));
        match_obj.put_element(DataElement::new(
            tags::ACCESSION_NUMBER,
            VR::SH,
            PrimitiveValue::from("ACC-1001"),
        ));
        match_obj.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.3.4.9999"),
        ));
        match_obj.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_SEQUENCE,
            VR::SQ,
            dicom_core::value::DataSetSequence::from(vec![sps_item]),
        ));

        let match_bytes =
            encode_dimse_object_bytes(match_obj, MODALITY_WORKLIST_FIND_UID, "1.2.840.10008.1.2.1")
                .unwrap();
        send_c_find_rsp(
            &mut stream,
            pc_id,
            MODALITY_WORKLIST_FIND_UID,
            cmd.message_id,
            DIMSE_STATUS_PENDING,
            Some(&match_bytes),
            65_536,
        )
        .await
        .unwrap();
        send_c_find_rsp(
            &mut stream,
            pc_id,
            MODALITY_WORKLIST_FIND_UID,
            cmd.message_id,
            DIMSE_STATUS_SUCCESS,
            None,
            65_536,
        )
        .await
        .unwrap();

        let rel = read_pdu(&mut stream, 1024).await.unwrap();
        assert_eq!(rel.pdu_type, PDU_RELEASE_RQ);
        write_pdu(&mut stream, PDU_RELEASE_RP, &[0u8; 4])
            .await
            .unwrap();
    });

    let req = crate::mwl::MwlQueryRequest {
        source_ae: "RIS_MWL".to_string(),
        scheduled_station_ae: Some("CT_01".to_string()),
        modality: Some("CT".to_string()),
        scheduled_date: Some("20261222".to_string()),
        accession_number: Some("ACC-1001".to_string()),
        ..crate::mwl::MwlQueryRequest::default()
    };
    let resp = crate::mwl::query_mwl_peer(&addr.to_string(), "TOMO_GW", &req, None)
        .await
        .unwrap();
    assert_eq!(resp.source_ae, "RIS_MWL");
    assert_eq!(resp.count, 1);
    let item = &resp.items[0];
    assert_eq!(item.patient_id.as_deref(), Some("PAT-001"));
    assert_eq!(item.patient_name.as_deref(), Some("DOE^JANE"));
    assert_eq!(item.accession_number.as_deref(), Some("ACC-1001"));
    assert_eq!(item.modality.as_deref(), Some("CT"));
    assert_eq!(item.scheduled_station_ae.as_deref(), Some("CT_01"));
    assert_eq!(item.scheduled_start_date.as_deref(), Some("20261222"));
    assert_eq!(
        item.study_uid_sha256.as_deref(),
        Some(crate::spool::sha256_hex("1.2.3.4.9999").as_str())
    );

    scp_task.await.unwrap();
}

#[tokio::test]
async fn reloadable_tls_acceptor_swaps_cert_and_retains_on_corrupt_file() {
    let dir = tempfile::TempDir::new().unwrap();
    let openssl = |args: &[&str]| {
        let out = std::process::Command::new("openssl")
            .current_dir(dir.path())
            .args(args)
            .output()
            .expect("openssl CLI available");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "2",
        "-subj",
        "/CN=cert-v1",
        "-keyout",
        "v1.key",
        "-out",
        "v1.crt",
    ]);
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "2",
        "-subj",
        "/CN=cert-v2",
        "-keyout",
        "v2.key",
        "-out",
        "v2.crt",
    ]);

    let active_cert = dir.path().join("tls.crt");
    let active_key = dir.path().join("tls.key");
    let v1_cert_bytes = std::fs::read(dir.path().join("v1.crt")).unwrap();
    let v2_cert_bytes = std::fs::read(dir.path().join("v2.crt")).unwrap();
    std::fs::copy(dir.path().join("v1.crt"), &active_cert).unwrap();
    std::fs::copy(dir.path().join("v1.key"), &active_key).unwrap();

    let reloader = ReloadableTlsAcceptor::new(
        DimseTlsConfig {
            cert_path: active_cert.clone(),
            key_path: active_key.clone(),
            client_ca_path: None,
        },
        Vec::new(),
    )
    .unwrap()
    .with_check_interval(Duration::ZERO);

    let a1 = reloader.current();
    assert!(std::sync::Arc::ptr_eq(
        a1.config(),
        reloader.current().config()
    ));

    // Replace cert/key with v2 (ensure mtime or size differs) and verify reload swaps acceptor.
    std::thread::sleep(Duration::from_millis(20));
    assert_ne!(v1_cert_bytes, v2_cert_bytes);
    std::fs::copy(dir.path().join("v2.crt"), &active_cert).unwrap();
    std::fs::copy(dir.path().join("v2.key"), &active_key).unwrap();

    let a2 = reloader.current();
    assert!(
        !std::sync::Arc::ptr_eq(a1.config(), a2.config()),
        "expected acceptor config Arc to swap after cert/key rotation"
    );

    // Corrupt cert file on disk -> reload must retain last valid acceptor (a2).
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&active_cert, "not-a-valid-pem").unwrap();
    let a3 = reloader.current();
    assert!(
        std::sync::Arc::ptr_eq(a2.config(), a3.config()),
        "expected previous valid acceptor to be retained on corrupt PEM"
    );
}

#[test]
fn dimse_n_command_round_trip_encodes_requested_sop_action_and_event_tags_in_order() {
    let commands = vec![
        DimseCommand {
            affected_sop_class_uid: String::new(),
            requested_sop_class_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string()),
            command_field: CMD_N_ACTION_RQ,
            message_id: Some(7),
            data_set_type: DIMSE_DATASET_PRESENT,
            requested_sop_instance_uid: Some(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
            ),
            action_type_id: Some(STGCMT_ACTION_REQUEST),
            ..DimseCommand::default()
        },
        DimseCommand {
            affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_ACTION_RSP,
            message_id_being_responded_to: Some(7),
            data_set_type: DIMSE_NO_DATASET,
            status: Some(DIMSE_STATUS_SUCCESS),
            affected_sop_instance_uid: Some(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
            ),
            action_type_id: Some(STGCMT_ACTION_REQUEST),
            ..DimseCommand::default()
        },
        DimseCommand {
            affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_EVENT_REPORT_RQ,
            message_id: Some(8),
            data_set_type: DIMSE_DATASET_PRESENT,
            affected_sop_instance_uid: Some(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
            ),
            event_type_id: Some(STGCMT_EVENT_FAILURES),
            ..DimseCommand::default()
        },
        DimseCommand {
            affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_EVENT_REPORT_RSP,
            message_id_being_responded_to: Some(8),
            data_set_type: DIMSE_NO_DATASET,
            status: Some(DIMSE_STATUS_SUCCESS),
            affected_sop_instance_uid: Some(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
            ),
            event_type_id: Some(STGCMT_EVENT_FAILURES),
            ..DimseCommand::default()
        },
    ];

    for cmd in commands {
        let wire = encode_dimse_command(&cmd);
        // Verify Group 0000 tags are emitted in strictly ascending element number.
        let mut pos = 0usize;
        let mut prev_elem: Option<u16> = None;
        while pos + 8 <= wire.len() {
            let group = u16::from_le_bytes([wire[pos], wire[pos + 1]]);
            let elem = u16::from_le_bytes([wire[pos + 2], wire[pos + 3]]);
            let len =
                u32::from_le_bytes([wire[pos + 4], wire[pos + 5], wire[pos + 6], wire[pos + 7]])
                    as usize;
            assert_eq!(group, 0x0000);
            if let Some(prev) = prev_elem {
                assert!(
                    elem > prev,
                    "expected ascending Group 0000 tags, got 0x{elem:04X} after 0x{prev:04X}"
                );
            }
            prev_elem = Some(elem);
            pos += 8 + len;
        }
        assert_eq!(pos, wire.len());
        assert_eq!(parse_dimse_command(&wire).unwrap(), cmd);
    }
}

#[test]
fn storage_commitment_datasets_round_trip_with_committed_and_failed_sequences() {
    let tx_uid = "2.25.12345678901234567890";
    let refs = vec![
        StorageCommitmentSopRef {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            sop_instance_uid: "1.2.3.4.1".to_string(),
        },
        StorageCommitmentSopRef {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.4".to_string(),
            sop_instance_uid: "1.2.3.4.2".to_string(),
        },
    ];
    let result = StorageCommitmentResult {
        transaction_uid: tx_uid.to_string(),
        event_type_id: STGCMT_EVENT_FAILURES,
        committed: vec![refs[0].clone()],
        failed: vec![
            StorageCommitmentFailedSop {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.4.99".to_string(),
                failure_reason: STGCMT_FAILURE_NO_SUCH_OBJECT,
            },
            StorageCommitmentFailedSop {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.4".to_string(),
                sop_instance_uid: "1.2.3.4.2".to_string(),
                failure_reason: STGCMT_FAILURE_CLASS_INSTANCE_CONFLICT,
            },
        ],
    };

    for ts_uid in ["1.2.840.10008.1.2.1", "1.2.840.10008.1.2"] {
        let action_ds = build_storage_commitment_action_dataset(tx_uid, &refs);
        let action_wire = encode_dimse_object_bytes(
            action_ds,
            STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
            ts_uid,
        )
        .expect("encode action dataset");
        let decoded_action = decode_dimse_object_bytes(
            STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
            ts_uid,
            &action_wire,
        )
        .expect("decode action dataset");
        let (got_tx, got_refs) =
            parse_storage_commitment_action_dataset(&decoded_action).expect("parse action");
        assert_eq!(got_tx, tx_uid);
        assert_eq!(got_refs, refs);

        let ev_ds = build_storage_commitment_event_dataset(&result);
        let ev_wire =
            encode_dimse_object_bytes(ev_ds, STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID, ts_uid)
                .expect("encode event dataset");
        let decoded_ev = decode_dimse_object_bytes(
            STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
            ts_uid,
            &ev_wire,
        )
        .expect("decode event dataset");
        let got_res = parse_storage_commitment_event_dataset(&decoded_ev, STGCMT_EVENT_FAILURES)
            .expect("parse event");
        assert_eq!(got_res, result);
    }
}

#[test]
fn dimse_n_create_and_n_set_commands_round_trip() {
    let cmds = vec![
        DimseCommand {
            affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_CREATE_RQ,
            message_id: Some(1),
            data_set_type: DIMSE_DATASET_PRESENT,
            affected_sop_instance_uid: Some("2.25.12345".to_string()),
            ..DimseCommand::default()
        },
        DimseCommand {
            affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_CREATE_RSP,
            message_id_being_responded_to: Some(1),
            data_set_type: DIMSE_NO_DATASET,
            status: Some(DIMSE_STATUS_SUCCESS),
            affected_sop_instance_uid: Some("2.25.12345".to_string()),
            ..DimseCommand::default()
        },
        DimseCommand {
            affected_sop_class_uid: String::new(),
            requested_sop_class_uid: Some(MPPS_SOP_CLASS_UID.to_string()),
            command_field: CMD_N_SET_RQ,
            message_id: Some(2),
            data_set_type: DIMSE_DATASET_PRESENT,
            requested_sop_instance_uid: Some("2.25.12345".to_string()),
            ..DimseCommand::default()
        },
        DimseCommand {
            affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_SET_RSP,
            message_id_being_responded_to: Some(2),
            data_set_type: DIMSE_NO_DATASET,
            status: Some(DIMSE_STATUS_SUCCESS),
            affected_sop_instance_uid: Some("2.25.12345".to_string()),
            ..DimseCommand::default()
        },
    ];
    for cmd in cmds {
        let wire = encode_dimse_command(&cmd);
        assert_eq!(parse_dimse_command(&wire).unwrap(), cmd);
    }
    assert!(is_supported_abstract_syntax(MODALITY_WORKLIST_FIND_UID));
    assert!(is_supported_abstract_syntax(MPPS_SOP_CLASS_UID));
    assert!(dicom_wildcard_match("CT_*", "CT_SCANNER_1", true));
    assert!(dicom_date_range_match("20261201-20261231", "20261230"));
    assert!(!dicom_date_range_match("20261201-20261215", "20261230"));
}
