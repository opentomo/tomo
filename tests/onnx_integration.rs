#![cfg(feature = "onnx")]

use std::path::PathBuf;
use std::sync::Arc;

use tomo::api::seed_phantoms_into_store;
use tomo::dicom_ingest::parse_dicom_instances;
use tomo::embedding::Embedder;
use tomo::onnx_embed::{OnnxEmbedder, OnnxEmbedderConfig};
use tomo::phantom::generate_phantom_dicom_files;
use tomo::schema::EMBEDDING_DIM;
use tomo::store::{DicomLanceStore, ReembedOptions, SearchMode};

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        } else {
            out.push(byte | 0x80);
        }
    }
}

fn push_key(field_num: u32, wire_type: u8, out: &mut Vec<u8>) {
    encode_varint(u64::from((field_num << 3) | u32::from(wire_type)), out);
}

fn push_varint_field(field_num: u32, val: u64, out: &mut Vec<u8>) {
    push_key(field_num, 0, out);
    encode_varint(val, out);
}

fn push_bytes_field(field_num: u32, data: &[u8], out: &mut Vec<u8>) {
    push_key(field_num, 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn encode_dim_value(val: i64) -> Vec<u8> {
    let mut d = Vec::new();
    push_varint_field(1, val as u64, &mut d);
    d
}

fn encode_dim_param(param: &str) -> Vec<u8> {
    let mut d = Vec::new();
    push_bytes_field(2, param.as_bytes(), &mut d);
    d
}

fn encode_tensor_value_info(name: &str, elem_type: u64, dims: &[Vec<u8>]) -> Vec<u8> {
    let mut shape = Vec::new();
    for dim in dims {
        push_bytes_field(1, dim, &mut shape);
    }
    let mut tensor_type = Vec::new();
    push_varint_field(1, elem_type, &mut tensor_type);
    push_bytes_field(2, &shape, &mut tensor_type);
    let mut type_proto = Vec::new();
    push_bytes_field(1, &tensor_type, &mut type_proto);
    let mut vi = Vec::new();
    push_bytes_field(1, name.as_bytes(), &mut vi);
    push_bytes_field(2, &type_proto, &mut vi);
    vi
}

fn encode_f32_tensor_proto(name: &str, dims: &[i64], values: &[f32]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(values.len() * 4);
    for &v in values {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    let mut tp = Vec::new();
    for &d in dims {
        push_varint_field(1, d as u64, &mut tp);
    }
    push_varint_field(2, 1, &mut tp); // TensorProto.DataType.FLOAT = 1
    push_bytes_field(8, name.as_bytes(), &mut tp);
    push_bytes_field(9, &raw, &mut tp);
    tp
}

fn encode_i64_tensor_proto(name: &str, dims: &[i64], values: &[i64]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(values.len() * 8);
    for &v in values {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    let mut tp = Vec::new();
    for &d in dims {
        push_varint_field(1, d as u64, &mut tp);
    }
    push_varint_field(2, 7, &mut tp); // TensorProto.DataType.INT64 = 7
    push_bytes_field(8, name.as_bytes(), &mut tp);
    push_bytes_field(9, &raw, &mut tp);
    tp
}

fn encode_attr_int(name: &str, val: i64) -> Vec<u8> {
    let mut a = Vec::new();
    push_bytes_field(1, name.as_bytes(), &mut a);
    push_varint_field(3, val as u64, &mut a);
    push_varint_field(20, 2, &mut a); // AttributeType.INT = 2
    a
}

fn encode_node(op_type: &str, name: &str, inputs: &[&str], outputs: &[&str], attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut n = Vec::new();
    for inp in inputs {
        push_bytes_field(1, inp.as_bytes(), &mut n);
    }
    for out_name in outputs {
        push_bytes_field(2, out_name.as_bytes(), &mut n);
    }
    push_bytes_field(3, name.as_bytes(), &mut n);
    push_bytes_field(4, op_type.as_bytes(), &mut n);
    for attr in attrs {
        push_bytes_field(5, attr, &mut n);
    }
    n
}

fn wrap_onnx_model(graph_bytes: &[u8]) -> Vec<u8> {
    let mut opset = Vec::new();
    push_varint_field(2, 17, &mut opset); // Opset 17 (ai.onnx default domain)
    let mut model = Vec::new();
    push_varint_field(1, 8, &mut model); // IR version 8
    push_bytes_field(2, b"tomo-test", &mut model);
    push_bytes_field(7, graph_bytes, &mut model);
    push_bytes_field(8, &opset, &mut model);
    model
}

/// Synthesizes a valid ONNX opset-17 graph:
/// `pixel_values [B,3,H,W]` -> `GlobalAveragePool` -> `Flatten` -> `MatMul(proj)` -> `[B, out_dim]`.
fn build_synthetic_vision_onnx(out_dim: usize) -> Vec<u8> {
    let mut proj = Vec::with_capacity(3 * out_dim);
    for c in 0..3 {
        for d in 0..out_dim {
            let phase = (d as f32) * 0.17 + (c as f32) * 1.1;
            proj.push(1.0 + 0.35 * phase.sin() + 0.15 * ((c as f32) - 1.0));
        }
    }

    let n1 = encode_node("GlobalAveragePool", "gap", &["pixel_values"], &["gap_out"], &[]);
    let n2 = encode_node(
        "Flatten",
        "flat",
        &["gap_out"],
        &["flat_out"],
        &[encode_attr_int("axis", 1)],
    );
    let n3 = encode_node("MatMul", "proj_mm", &["flat_out", "proj_w"], &["embedding"], &[]);

    let init = encode_f32_tensor_proto("proj_w", &[3, out_dim as i64], &proj);
    let inp_vi = encode_tensor_value_info(
        "pixel_values",
        1,
        &[
            encode_dim_param("batch"),
            encode_dim_value(3),
            encode_dim_param("h"),
            encode_dim_param("w"),
        ],
    );
    let out_vi = encode_tensor_value_info(
        "embedding",
        1,
        &[encode_dim_param("batch"), encode_dim_value(out_dim as i64)],
    );

    let mut graph = Vec::new();
    push_bytes_field(1, &n1, &mut graph);
    push_bytes_field(1, &n2, &mut graph);
    push_bytes_field(1, &n3, &mut graph);
    push_bytes_field(2, b"synthetic_vision", &mut graph);
    push_bytes_field(5, &init, &mut graph);
    push_bytes_field(11, &inp_vi, &mut graph);
    push_bytes_field(12, &out_vi, &mut graph);
    wrap_onnx_model(&graph)
}

/// Synthesizes a valid ONNX opset-17 text encoder:
/// `(input_ids, attention_mask) [B,S]` -> `Gather(vocab_table)` * `mask_f [B,S,1]` -> `[B,S,out_dim]`.
fn build_synthetic_text_onnx(vocab_size: usize, out_dim: usize) -> Vec<u8> {
    let mut table = Vec::with_capacity(vocab_size * out_dim);
    for tok in 0..vocab_size {
        for d in 0..out_dim {
            let angle = ((tok as f32) + 1.0) * ((d as f32) + 1.0) * 0.23;
            table.push(angle.sin() + 0.25 * (tok as f32 / vocab_size as f32));
        }
    }

    let n1 = encode_node(
        "Gather",
        "gather_tok",
        &["vocab_table", "input_ids"],
        &["tok_emb"],
        &[encode_attr_int("axis", 0)],
    );
    let n2 = encode_node(
        "Cast",
        "mask_cast",
        &["attention_mask"],
        &["mask_f"],
        &[encode_attr_int("to", 1)],
    );
    let n3 = encode_node("Unsqueeze", "mask_unsq", &["mask_f", "unsq_axes"], &["mask_3d"], &[]);
    let n4 = encode_node("Mul", "mask_mul", &["tok_emb", "mask_3d"], &["embedding"], &[]);

    let init_table = encode_f32_tensor_proto(
        "vocab_table",
        &[vocab_size as i64, out_dim as i64],
        &table,
    );
    let init_axes = encode_i64_tensor_proto("unsq_axes", &[1], &[-1]);

    let inp_ids = encode_tensor_value_info(
        "input_ids",
        7,
        &[encode_dim_param("batch"), encode_dim_param("seq")],
    );
    let inp_mask = encode_tensor_value_info(
        "attention_mask",
        7,
        &[encode_dim_param("batch"), encode_dim_param("seq")],
    );
    let out_vi = encode_tensor_value_info(
        "embedding",
        1,
        &[
            encode_dim_param("batch"),
            encode_dim_param("seq"),
            encode_dim_value(out_dim as i64),
        ],
    );

    let mut graph = Vec::new();
    push_bytes_field(1, &n1, &mut graph);
    push_bytes_field(1, &n2, &mut graph);
    push_bytes_field(1, &n3, &mut graph);
    push_bytes_field(1, &n4, &mut graph);
    push_bytes_field(2, b"synthetic_text", &mut graph);
    push_bytes_field(5, &init_table, &mut graph);
    push_bytes_field(5, &init_axes, &mut graph);
    push_bytes_field(11, &inp_ids, &mut graph);
    push_bytes_field(11, &inp_mask, &mut graph);
    push_bytes_field(12, &out_vi, &mut graph);
    wrap_onnx_model(&graph)
}

fn minimal_wordpiece_tokenizer_json() -> Vec<u8> {
    br#"{
  "version": "1.0",
  "truncation": null,
  "padding": null,
  "added_tokens": [
    {"id": 0, "content": "[UNK]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
    {"id": 1, "content": "[CLS]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
    {"id": 2, "content": "[SEP]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true}
  ],
  "normalizer": {"type": "Lowercase"},
  "pre_tokenizer": {"type": "WhitespaceSplit"},
  "post_processor": null,
  "decoder": null,
  "model": {
    "type": "WordLevel",
    "vocab": {
      "[UNK]": 0,
      "[CLS]": 1,
      "[SEP]": 2,
      "ct": 3,
      "chest": 4,
      "spiculated": 5,
      "nodule": 6,
      "lung": 7,
      "mri": 8,
      "brain": 9,
      "ring": 10,
      "enhancing": 11,
      "frontal": 12,
      "rivera": 13,
      "chen": 14
    },
    "unk_token": "[UNK]"
  }
}"#
    .to_vec()
}

fn has_loadable_ort_library() -> bool {
    if let Ok(env_val) = std::env::var("ORT_DYLIB_PATH") {
        if !env_val.trim().is_empty() && std::path::Path::new(&env_val).exists() {
            return true;
        }
    }
    [
        "/opt/homebrew/lib/libonnxruntime.dylib",
        "/usr/local/lib/libonnxruntime.dylib",
        "/usr/lib/libonnxruntime.so",
        "/usr/local/lib/libonnxruntime.so",
        "/usr/lib/x86_64-linux-gnu/libonnxruntime.so",
        "/usr/lib/aarch64-linux-gnu/libonnxruntime.so",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists())
}

#[test]
fn onnx_config_validation_rejects_bad_bounds_and_missing_tokenizer() {
    let mut cfg = OnnxEmbedderConfig {
        vision_model_path: PathBuf::from("vision.onnx"),
        text_model_path: Some(PathBuf::from("text.onnx")),
        tokenizer_path: None,
        ..Default::default()
    };
    let err = cfg.validate().unwrap_err();
    assert!(err.to_string().contains("tokenizer"));

    cfg.tokenizer_path = Some(PathBuf::from("tokenizer.json"));
    cfg.image_size = 2;
    assert!(cfg.validate().is_err());

    cfg.image_size = 224;
    cfg.max_tokens = 1;
    assert!(cfg.validate().is_err());

    cfg.max_tokens = 77;
    cfg.intra_threads = 0;
    assert!(cfg.validate().is_err());

    cfg.intra_threads = 2;
    assert!(cfg.validate().is_ok());

    let missing_dylib_cfg = OnnxEmbedderConfig {
        dylib_path: Some(PathBuf::from("/nonexistent/libonnxruntime.missing")),
        ..Default::default()
    };
    let vision_onnx = build_synthetic_vision_onnx(512);
    let err = match OnnxEmbedder::from_memory(missing_dylib_cfg, &vision_onnx, None, None) {
        Ok(_) => panic!("expected missing dylib path to return EmbedError::Onnx"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("unable to dynamically load ONNX Runtime"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onnx_runtime_vision_and_multimodal_store_end_to_end() {
    if !has_loadable_ort_library() {
        if std::env::var("ORT_REQUIRE_RUNTIME").as_deref() == Ok("1") {
            panic!("ORT_REQUIRE_RUNTIME=1 is set but no loadable libonnxruntime shared library was found");
        }
        eprintln!(
            "skipping live ONNX Runtime integration test (set ORT_DYLIB_PATH or install libonnxruntime to enable)"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let phantom_dir = tmp.path().join("phantoms");
    let phantom_paths = generate_phantom_dicom_files(&phantom_dir).unwrap();
    let mut raw_instances = Vec::with_capacity(phantom_paths.len());
    for p in phantom_paths {
        raw_instances.push(bytes::Bytes::from(std::fs::read(p).unwrap()));
    }
    let parsed = parse_dicom_instances(&raw_instances).unwrap();

    // 1. Vision-only ONNX mode (512-d BioMedCLIP-shaped output adapted -> 768-d)
    let vision_only_onnx = build_synthetic_vision_onnx(512);
    let vision_cfg = OnnxEmbedderConfig {
        image_size: 64,
        intra_threads: 2,
        ..Default::default()
    };
    let vision_embedder = Arc::new(
        OnnxEmbedder::from_memory(vision_cfg, &vision_only_onnx, None, None).unwrap(),
    );
    assert_eq!(vision_embedder.name(), "onnx-vision");
    assert!(!vision_embedder.is_multimodal());

    let vision_store = DicomLanceStore::new(tmp.path().join("store_vision")).with_embedder(vision_embedder);
    let report_v = vision_store.ingest(&parsed).await.unwrap();
    assert_eq!(report_v.series_ingested, 4);
    assert_eq!(report_v.frames_ingested, 128);
    assert_eq!(vision_store.embedder_name(), "onnx-vision");

    let sim_hits_v = vision_store
        .find_similar_frames(
            "1.2.826.0.1.3680043.10.5432.1001",
            "1.2.826.0.1.3680043.10.5432.1001.1",
            "1.2.826.0.1.3680043.10.5432.1001.1.23",
            1,
            5,
            false,
        )
        .await
        .unwrap();
    assert_eq!(sim_hits_v.len(), 5);
    assert!(sim_hits_v.iter().all(|h| h.similarity.is_finite()));

    let hybrid_hits_v = vision_store
        .search_series_with_mode(Some("spiculated"), None, None, 10, SearchMode::Hybrid)
        .await
        .unwrap();
    assert!(!hybrid_hits_v.is_empty());

    // 2. Multimodal Vision + Text ONNX mode (shared 768-d space with tokenizer)
    let vision_768_onnx = build_synthetic_vision_onnx(EMBEDDING_DIM as usize);
    let text_768_onnx = build_synthetic_text_onnx(32, EMBEDDING_DIM as usize);
    let tok_json = minimal_wordpiece_tokenizer_json();
    let mm_cfg = OnnxEmbedderConfig {
        image_size: 64,
        max_tokens: 32,
        intra_threads: 2,
        ..Default::default()
    };
    let mm_embedder = Arc::new(
        OnnxEmbedder::from_memory(
            mm_cfg,
            &vision_768_onnx,
            Some(&text_768_onnx),
            Some(&tok_json),
        )
        .unwrap(),
    );
    assert_eq!(mm_embedder.name(), "onnx-multimodal");
    assert!(mm_embedder.is_multimodal());

    let v_ct = mm_embedder.embed_text("chest ct spiculated nodule").await.unwrap();
    let v_mr = mm_embedder.embed_text("brain mri ring enhancing").await.unwrap();
    assert_eq!(v_ct.len(), EMBEDDING_DIM as usize);
    assert_eq!(v_mr.len(), EMBEDDING_DIM as usize);
    assert_ne!(v_ct, v_mr);

    let mm_store = DicomLanceStore::new(tmp.path().join("store_multimodal")).with_embedder(mm_embedder);
    let report_m = mm_store.ingest(&parsed).await.unwrap();
    assert_eq!(report_m.series_ingested, 4);
    assert_eq!(report_m.frames_ingested, 128);
    assert_eq!(mm_store.embedder_name(), "onnx-multimodal");

    let vec_hits_m = mm_store
        .search_series_with_mode(Some("spiculated nodule"), None, None, 10, SearchMode::Vector)
        .await
        .unwrap();
    assert!(!vec_hits_m.is_empty());
    assert!(vec_hits_m
        .iter()
        .all(|s| s.max_score.unwrap_or(0.0).is_finite()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onnx_reembed_migrates_existing_local_store_in_place() {
    if !has_loadable_ort_library() {
        if std::env::var("ORT_REQUIRE_RUNTIME").as_deref() == Ok("1") {
            panic!("ORT_REQUIRE_RUNTIME=1 is set but no loadable libonnxruntime shared library was found");
        }
        eprintln!("skipping live ONNX re-embed test (set ORT_DYLIB_PATH or install libonnxruntime)");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("migrated_store");

    // 1. Ingest with default local-multimodal-768 embedder
    {
        let initial_store = DicomLanceStore::new(&store_path);
        seed_phantoms_into_store(&initial_store).await.unwrap();
        assert_eq!(initial_store.embedder_name(), "local-multimodal-768");
    }

    // 2. Reopen same storage root with CPU ONNX multimodal embedder and re-embed in place
    let vision_onnx = build_synthetic_vision_onnx(EMBEDDING_DIM as usize);
    let text_onnx = build_synthetic_text_onnx(32, EMBEDDING_DIM as usize);
    let tok_json = minimal_wordpiece_tokenizer_json();
    let cfg = OnnxEmbedderConfig {
        image_size: 64,
        max_tokens: 32,
        intra_threads: 2,
        ..Default::default()
    };
    let onnx_embedder = Arc::new(
        OnnxEmbedder::from_memory(cfg, &vision_onnx, Some(&text_onnx), Some(&tok_json)).unwrap(),
    );

    let migrated_store = DicomLanceStore::new(&store_path).with_embedder(onnx_embedder);
    let before_stats = migrated_store.get_stats().await.unwrap();
    let report = migrated_store
        .reembed_datasets(&ReembedOptions::default())
        .await
        .unwrap();
    assert_eq!(report.embedder, "onnx-multimodal");
    assert_eq!(report.series_reembedded, 4);
    assert_eq!(report.frames_reembedded, 128);
    assert!(report.series_version > before_stats.series_dataset.version);
    assert!(report.frames_version > before_stats.frames_dataset.version);

    let after_stats = migrated_store.get_stats().await.unwrap();
    assert_eq!(after_stats.embedder, "onnx-multimodal");
    assert_eq!(after_stats.blob_v2_kind_sample.as_deref(), Some("Packed"));

    let sim_hits = migrated_store
        .find_similar_frames(
            "1.2.826.0.1.3680043.10.5432.1001",
            "1.2.826.0.1.3680043.10.5432.1001.1",
            "1.2.826.0.1.3680043.10.5432.1001.1.23",
            1,
            5,
            false,
        )
        .await
        .unwrap();
    assert_eq!(sim_hits.len(), 5);

    let vec_hits = migrated_store
        .search_series_with_mode(Some("spiculated nodule"), None, None, 10, SearchMode::Vector)
        .await
        .unwrap();
    assert!(!vec_hits.is_empty());
}
