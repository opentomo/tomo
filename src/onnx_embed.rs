use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::embedding::{
    compose_multimodal_vector, hash_text_features, l2_normalize, normalize_slice_in_place,
    EmbedError, PIXEL_DIMS, TEXT_DIMS,
};
use crate::schema::{FrameRecord, EMBEDDING_DIM};

/// RGB normalization presets supported for ONNX vision models.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ImageNormPreset {
    #[default]
    Clip,
    ImageNet,
    ZeroOne,
    Custom {
        mean: [f32; 3],
        std: [f32; 3],
    },
}

impl ImageNormPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clip => "clip",
            Self::ImageNet => "imagenet",
            Self::ZeroOne => "zero-one",
            Self::Custom { .. } => "custom",
        }
    }

    pub fn mean_std(self) -> ([f32; 3], [f32; 3]) {
        match self {
            Self::Clip => (
                [0.481_454_66, 0.457_827_5, 0.408_210_73],
                [0.268_629_54, 0.261_302_6, 0.275_777_1],
            ),
            Self::ImageNet => ([0.485, 0.456, 0.406], [0.229, 0.224, 0.225]),
            Self::ZeroOne => ([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
            Self::Custom { mean, std } => (mean, std),
        }
    }
}

/// Parses `--onnx-norm` / `ONNX_NORM` preset names cleanly.
pub fn parse_image_norm_preset(raw: &str) -> Result<ImageNormPreset, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "clip" | "biomedclip" | "openai" => Ok(ImageNormPreset::Clip),
        "imagenet" | "resnet" | "dinov2" => Ok(ImageNormPreset::ImageNet),
        "zero-one" | "zero_one" | "01" | "unit" => Ok(ImageNormPreset::ZeroOne),
        other => Err(format!(
            "unsupported ONNX image norm preset {other:?}; expected clip, imagenet, or zero-one"
        )),
    }
}

/// Configuration for the CPU-only ONNX Runtime embedder (`--features onnx`).
#[derive(Debug, Clone)]
pub struct OnnxEmbedderConfig {
    pub vision_model_path: PathBuf,
    pub text_model_path: Option<PathBuf>,
    pub tokenizer_path: Option<PathBuf>,
    pub dylib_path: Option<PathBuf>,
    pub image_size: usize,
    pub norm: ImageNormPreset,
    pub max_tokens: usize,
    pub intra_threads: usize,
}

impl Default for OnnxEmbedderConfig {
    fn default() -> Self {
        Self {
            vision_model_path: PathBuf::new(),
            text_model_path: None,
            tokenizer_path: None,
            dylib_path: None,
            image_size: 224,
            norm: ImageNormPreset::Clip,
            max_tokens: 77,
            intra_threads: 4,
        }
    }
}

impl OnnxEmbedderConfig {
    /// Validates ONNX embedder bounds and text-tokenizer pairing.
    pub fn validate(&self) -> Result<(), EmbedError> {
        if !(8..=2048).contains(&self.image_size) {
            return Err(EmbedError::Onnx(format!(
                "ONNX image_size must be in 8..=2048, got {}",
                self.image_size
            )));
        }
        if !(4..=4096).contains(&self.max_tokens) {
            return Err(EmbedError::Onnx(format!(
                "ONNX max_tokens must be in 4..=4096, got {}",
                self.max_tokens
            )));
        }
        if self.intra_threads == 0 {
            return Err(EmbedError::Onnx(
                "ONNX intra_threads must be at least 1".to_string(),
            ));
        }
        if self.text_model_path.is_some() && self.tokenizer_path.is_none() {
            return Err(EmbedError::Onnx(
                "ONNX text model configured without --onnx-tokenizer / ONNX_TOKENIZER".to_string(),
            ));
        }
        Ok(())
    }
}

fn decode_scalar_pixel(frame: &FrameRecord, byte_offset: usize, bytes_per_sample: usize) -> f64 {
    let slope = if frame.rescale_slope.is_finite() {
        frame.rescale_slope
    } else {
        1.0
    };
    let intercept = if frame.rescale_intercept.is_finite() {
        frame.rescale_intercept
    } else {
        0.0
    };
    let raw = match bytes_per_sample {
        4 => {
            let b = [
                frame.pixel_bytes[byte_offset],
                frame.pixel_bytes[byte_offset + 1],
                frame.pixel_bytes[byte_offset + 2],
                frame.pixel_bytes[byte_offset + 3],
            ];
            if frame.pixel_representation == 1 {
                i32::from_le_bytes(b) as f64
            } else {
                u32::from_le_bytes(b) as f64
            }
        }
        2 => {
            let b = [
                frame.pixel_bytes[byte_offset],
                frame.pixel_bytes[byte_offset + 1],
            ];
            if frame.pixel_representation == 1 {
                i16::from_le_bytes(b) as f64
            } else {
                u16::from_le_bytes(b) as f64
            }
        }
        _ => frame.pixel_bytes[byte_offset] as f64,
    };
    let val = raw * slope + intercept;
    if val.is_finite() {
        val
    } else {
        0.0
    }
}

/// Converts a DICOM `FrameRecord` into planar NCHW `[1, 3, image_size, image_size]` RGB floats.
///
/// Applies rescale slope/intercept, DICOM VOI windowing (or min/max fallback), `MONOCHROME1`
/// inversion, aspect-stretched bilinear resampling, and channel normalization.
pub fn preprocess_frame_to_nchw_rgb(
    frame: &FrameRecord,
    image_size: usize,
    norm: ImageNormPreset,
) -> Vec<f32> {
    let target = image_size.max(1);
    let plane_len = target * target;
    let (mean, std) = norm.mean_std();
    let safe_std = [
        if std[0].is_finite() && std[0].abs() > 1e-6 {
            std[0]
        } else {
            1.0
        },
        if std[1].is_finite() && std[1].abs() > 1e-6 {
            std[1]
        } else {
            1.0
        },
        if std[2].is_finite() && std[2].abs() > 1e-6 {
            std[2]
        } else {
            1.0
        },
    ];

    let mut out = vec![0.0_f32; 3 * plane_len];
    for c in 0..3 {
        let m = if mean[c].is_finite() { mean[c] } else { 0.0 };
        let fill = -m / safe_std[c];
        out[c * plane_len..(c + 1) * plane_len].fill(fill);
    }

    if frame.rows <= 0 || frame.columns <= 0 || frame.samples_per_pixel <= 0 {
        return out;
    }
    let rows = frame.rows as usize;
    let cols = frame.columns as usize;
    let spp = frame.samples_per_pixel as usize;
    let bytes_per_sample = match frame.bits_allocated {
        8 => 1,
        16 => 2,
        32 => 4,
        _ => return out,
    };
    let Some(pixel_count) = rows.checked_mul(cols) else {
        return out;
    };
    let Some(expected) = pixel_count
        .checked_mul(spp)
        .and_then(|v| v.checked_mul(bytes_per_sample))
    else {
        return out;
    };
    if frame.pixel_bytes.len() < expected {
        return out;
    }

    let mut rgb_src = vec![[0.0_f64; 3]; pixel_count];
    if spp == 1 {
        let mut scalars = Vec::with_capacity(pixel_count);
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        for idx in 0..pixel_count {
            let v = decode_scalar_pixel(frame, idx * bytes_per_sample, bytes_per_sample);
            min_v = min_v.min(v);
            max_v = max_v.max(v);
            scalars.push(v);
        }
        let (wc, ww) = if frame.window_center.is_finite()
            && frame.window_width.is_finite()
            && frame.window_width > 1.0
        {
            (frame.window_center, frame.window_width)
        } else if min_v.is_finite()
            && max_v.is_finite()
            && max_v > min_v
            && (max_v - min_v).is_finite()
        {
            let span = max_v - min_v;
            (min_v + span * 0.5, span.max(1.0))
        } else {
            (40.0, 400.0)
        };
        let lower = wc - ww * 0.5;
        let inv_ww = 1.0 / ww.max(1.0);
        let invert = frame
            .photometric_interpretation
            .trim()
            .eq_ignore_ascii_case("MONOCHROME1");
        for (dst, &val) in rgb_src.iter_mut().zip(scalars.iter()) {
            let mut unit = ((val - lower) * inv_ww).clamp(0.0, 1.0);
            if !unit.is_finite() {
                unit = 0.0;
            }
            if invert {
                unit = 1.0 - unit;
            }
            *dst = [unit, unit, unit];
        }
    } else {
        let max_code = match frame.bits_allocated {
            8 => 255.0_f64,
            _ => {
                let stored = frame.bits_stored.clamp(1, 31) as u32;
                ((1_u64 << stored) - 1) as f64
            }
        };
        let denom = max_code.max(1.0);
        for (idx, dst) in rgb_src.iter_mut().enumerate() {
            for (c, ch) in dst.iter_mut().enumerate() {
                let off = (idx * spp + c) * bytes_per_sample;
                let v = (decode_scalar_pixel(frame, off, bytes_per_sample) / denom).clamp(0.0, 1.0);
                *ch = if v.is_finite() { v } else { 0.0 };
            }
        }
    }

    for dy in 0..target {
        let fy = if rows <= 1 {
            0.0
        } else {
            ((dy as f64 + 0.5) * (rows as f64) / (target as f64) - 0.5).clamp(0.0, (rows - 1) as f64)
        };
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(rows - 1);
        let wy = fy - (y0 as f64);

        for dx in 0..target {
            let fx = if cols <= 1 {
                0.0
            } else {
                ((dx as f64 + 0.5) * (cols as f64) / (target as f64) - 0.5)
                    .clamp(0.0, (cols - 1) as f64)
            };
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(cols - 1);
            let wx = fx - (x0 as f64);

            let p00 = rgb_src[y0 * cols + x0];
            let p10 = rgb_src[y0 * cols + x1];
            let p01 = rgb_src[y1 * cols + x0];
            let p11 = rgb_src[y1 * cols + x1];

            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let out_idx = dy * target + dx;
            for c in 0..3 {
                let interp = (p00[c] * w00 + p10[c] * w10 + p01[c] * w01 + p11[c] * w11) as f32;
                let m = if mean[c].is_finite() { mean[c] } else { 0.0 };
                let normed = (interp - m) / safe_std[c];
                out[c * plane_len + out_idx] = if normed.is_finite() { normed } else { 0.0 };
            }
        }
    }

    out
}

/// Adapts an arbitrary ONNX output embedding vector into a unit-L2-normalized `768-d` vector.
///
/// Vectors shorter than 768 are L2-normalized first and zero-padded so cosine similarity is
/// preserved identically (`dot(u_pad, v_pad) == dot(u, v)`). Longer vectors use a deterministic
/// SHA-256 Rademacher projection down to 768 dimensions.
pub fn adapt_embedding_to_768(raw: &[f32]) -> Result<Vec<f32>, EmbedError> {
    let sanitized: Vec<f32> = raw
        .iter()
        .map(|&v| if v.is_finite() { v } else { 0.0 })
        .collect();
    if sanitized.is_empty() || sanitized.iter().all(|&v| v == 0.0) {
        return Err(EmbedError::InvalidResponse(
            "ONNX model returned an empty or all-zero embedding vector".to_string(),
        ));
    }

    let dim = EMBEDDING_DIM as usize;
    let mut out = vec![0.0_f32; dim];

    if sanitized.len() <= dim {
        let mut sub = sanitized;
        l2_normalize(&mut sub);
        out[..sub.len()].copy_from_slice(&sub);
        return Ok(out);
    }

    let scale = 1.0_f32 / (dim as f32).sqrt();
    for (src_idx, &val) in sanitized.iter().enumerate() {
        if val == 0.0 {
            continue;
        }
        let mut h1 = Sha256::new();
        h1.update(b"onnx-rademacher-1:");
        h1.update((src_idx as u64).to_le_bytes());
        let d1 = h1.finalize();
        let target_a = (u16::from_le_bytes([d1[0], d1[1]]) as usize) % dim;
        let sign_a = if d1[2] & 1 == 0 { 1.0_f32 } else { -1.0_f32 };
        out[target_a] += val * sign_a * scale;

        let target_b = (u16::from_le_bytes([d1[3], d1[4]]) as usize) % dim;
        let sign_b = if d1[5] & 1 == 0 { 1.0_f32 } else { -1.0_f32 };
        out[target_b] += val * sign_b * scale;
    }

    l2_normalize(&mut out);
    Ok(out)
}

/// Pools `[D]`, `[1, D]`, or `[1, seq_len, D]` ONNX tensor outputs into a single `Vec<f32>`.
pub fn pool_sequence_output(
    shape: &[i64],
    data: &[f32],
    attention_mask: Option<&[i64]>,
) -> Result<Vec<f32>, EmbedError> {
    match shape {
        [dim] if *dim > 0 => {
            let d = *dim as usize;
            if data.len() < d {
                return Err(EmbedError::InvalidResponse(format!(
                    "1D ONNX output truncated: expected {d}, got {}",
                    data.len()
                )));
            }
            Ok(data[..d].to_vec())
        }
        [1, dim] if *dim > 0 => {
            let d = *dim as usize;
            if data.len() < d {
                return Err(EmbedError::InvalidResponse(format!(
                    "2D ONNX output truncated: expected {d}, got {}",
                    data.len()
                )));
            }
            Ok(data[..d].to_vec())
        }
        [1, seq_len, dim] if *seq_len > 0 && *dim > 0 => {
            let s = *seq_len as usize;
            let d = *dim as usize;
            let need = s * d;
            if data.len() < need {
                return Err(EmbedError::InvalidResponse(format!(
                    "3D ONNX output truncated: expected {need}, got {}",
                    data.len()
                )));
            }
            let mut pooled = vec![0.0_f32; d];
            let mut count = 0usize;
            for t in 0..s {
                let keep = attention_mask
                    .and_then(|m| m.get(t))
                    .is_none_or(|&flag| flag != 0);
                if keep {
                    let row = &data[t * d..(t + 1) * d];
                    for (acc, &v) in pooled.iter_mut().zip(row.iter()) {
                        *acc += if v.is_finite() { v } else { 0.0 };
                    }
                    count += 1;
                }
            }
            if count == 0 {
                count = s;
                pooled.fill(0.0);
                for t in 0..s {
                    let row = &data[t * d..(t + 1) * d];
                    for (acc, &v) in pooled.iter_mut().zip(row.iter()) {
                        *acc += if v.is_finite() { v } else { 0.0 };
                    }
                }
            }
            let inv = 1.0_f32 / (count as f32);
            for acc in &mut pooled {
                *acc *= inv;
            }
            Ok(pooled)
        }
        other => Err(EmbedError::InvalidResponse(format!(
            "unsupported ONNX output shape {other:?}; expected [D], [1, D], or [1, S, D]"
        ))),
    }
}

/// Deterministic folding projection from 768-d ONNX vision vector into the 256-d pixel sub-space.
pub fn project_vision_to_pixel_dims(vision_768: &[f32]) -> [f32; PIXEL_DIMS] {
    let mut out = [0.0_f32; PIXEL_DIMS];
    for (i, &val) in vision_768.iter().enumerate() {
        let sign = if (i / PIXEL_DIMS).is_multiple_of(2) {
            1.0_f32
        } else {
            -1.0_f32
        };
        out[i % PIXEL_DIMS] += if val.is_finite() { val * sign } else { 0.0 };
    }
    normalize_slice_in_place(&mut out);
    out
}

/// Fuses hashed clinical text (`512-d`) with mean-pooled ONNX vision (`256-d`) when no text
/// ONNX encoder is configured.
pub fn compose_vision_only_series_vector(
    searchable_text: &str,
    vision_vecs: &[Vec<f32>],
) -> Vec<f32> {
    let text_feat = hash_text_features(searchable_text);
    let mut avg_pixel = [0.0_f32; PIXEL_DIMS];
    if !vision_vecs.is_empty() {
        let denom = vision_vecs.len() as f32;
        for v in vision_vecs {
            let proj = project_vision_to_pixel_dims(v);
            for (acc, &p) in avg_pixel.iter_mut().zip(proj.iter()) {
                *acc += p / denom;
            }
        }
        normalize_slice_in_place(&mut avg_pixel);
    }
    compose_multimodal_vector(&text_feat, &avg_pixel, 0.85, 0.5268)
}

/// Fuses ONNX text (`0.65`) and mean-pooled ONNX vision (`0.35`) vectors in a shared 768-d space.
pub fn compose_multimodal_series_vector(
    text_vec: Option<&[f32]>,
    vision_vecs: &[Vec<f32>],
) -> Vec<f32> {
    let dim = EMBEDDING_DIM as usize;
    let mut avg_vision = vec![0.0_f32; dim];
    if !vision_vecs.is_empty() {
        let denom = vision_vecs.len() as f32;
        for v in vision_vecs {
            for (acc, &val) in avg_vision.iter_mut().zip(v.iter()) {
                *acc += if val.is_finite() { val / denom } else { 0.0 };
            }
        }
        l2_normalize(&mut avg_vision);
    }

    match (text_vec, vision_vecs.is_empty()) {
        (Some(t), true) => {
            let mut out = t.to_vec();
            out.resize(dim, 0.0);
            l2_normalize(&mut out);
            out
        }
        (Some(t), false) => {
            let mut out = vec![0.0_f32; dim];
            for ((dst, &tv), &vv) in out.iter_mut().zip(t.iter()).zip(avg_vision.iter()) {
                *dst = 0.65 * tv + 0.35 * vv;
            }
            l2_normalize(&mut out);
            out
        }
        (None, false) => avg_vision,
        (None, true) => {
            let zero_text = [0.0_f32; TEXT_DIMS];
            let zero_pix = [0.0_f32; PIXEL_DIMS];
            compose_multimodal_vector(&zero_text, &zero_pix, 1.0, 0.0)
        }
    }
}

#[cfg(feature = "onnx")]
mod runtime {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use ort::environment::Environment;
    use ort::session::{builder::GraphOptimizationLevel, Session, SessionInputValue};
    use ort::value::Tensor;
    use tokenizers::Tokenizer;
    use tokio::task;

    use super::{
        adapt_embedding_to_768, compose_multimodal_series_vector,
        compose_vision_only_series_vector, pool_sequence_output, preprocess_frame_to_nchw_rgb,
        ImageNormPreset, OnnxEmbedderConfig,
    };
    use crate::embedding::{BoxFuture, EmbedError, Embedder, LocalMultimodalEmbedder};
    use crate::schema::{FrameRecord, SeriesRecord};

    const MAX_SERIES_SAMPLE_FRAMES: usize = 8;

    static ORT_ENV: Mutex<Option<Environment>> = Mutex::new(None);

    fn platform_default_dylib_candidates() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(env_path) = std::env::var_os("ORT_DYLIB_PATH") {
            let p = PathBuf::from(env_path);
            if !p.as_os_str().is_empty() {
                out.push(p);
            }
        }
        #[cfg(target_os = "macos")]
        {
            out.push(PathBuf::from("/opt/homebrew/lib/libonnxruntime.dylib"));
            out.push(PathBuf::from("/usr/local/lib/libonnxruntime.dylib"));
            out.push(PathBuf::from("libonnxruntime.dylib"));
        }
        #[cfg(target_os = "linux")]
        {
            out.push(PathBuf::from("/usr/lib/libonnxruntime.so"));
            out.push(PathBuf::from("/usr/local/lib/libonnxruntime.so"));
            out.push(PathBuf::from(
                "/usr/lib/x86_64-linux-gnu/libonnxruntime.so",
            ));
            out.push(PathBuf::from(
                "/usr/lib/aarch64-linux-gnu/libonnxruntime.so",
            ));
            out.push(PathBuf::from("libonnxruntime.so"));
        }
        #[cfg(target_os = "windows")]
        {
            out.push(PathBuf::from("onnxruntime.dll"));
        }
        out
    }

    /// Initializes the global ONNX Runtime environment using `load-dynamic`.
    pub fn init_ort_environment(explicit_dylib: Option<&Path>) -> Result<Environment, EmbedError> {
        let mut guard = ORT_ENV
            .lock()
            .map_err(|_| EmbedError::Onnx("ORT environment mutex poisoned".to_string()))?;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }

        let candidates: Vec<PathBuf> = match explicit_dylib {
            Some(p) => vec![p.to_path_buf()],
            None => platform_default_dylib_candidates(),
        };

        let mut errors = Vec::new();
        for candidate in &candidates {
            match ort::init_from(candidate) {
                Ok(builder) => {
                    let env = builder
                        .with_name("tomo")
                        .build()
                        .map_err(|e| EmbedError::Onnx(format!("failed to build ORT env: {e}")))?;
                    *guard = Some(env.clone());
                    return Ok(env);
                }
                Err(err) => {
                    errors.push(format!("{} ({err})", candidate.display()));
                }
            }
        }

        Err(EmbedError::Onnx(format!(
            "unable to dynamically load ONNX Runtime shared library; tried [{}]. \
             Install libonnxruntime and set ORT_DYLIB_PATH or pass --onnx-dylib.",
            errors.join(", ")
        )))
    }

    fn build_session_from_file(
        env: &Environment,
        path: &Path,
        intra_threads: usize,
    ) -> Result<Session, EmbedError> {
        Session::builder(env)
            .map_err(|e| EmbedError::Onnx(format!("Session::builder failed: {e}")))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| EmbedError::Onnx(format!("with_optimization_level failed: {e}")))?
            .with_intra_threads(intra_threads)
            .map_err(|e| EmbedError::Onnx(format!("with_intra_threads failed: {e}")))?
            .commit_from_file(path)
            .map_err(|e| {
                EmbedError::Onnx(format!(
                    "failed to load ONNX model '{}': {e}",
                    path.display()
                ))
            })
    }

    fn build_session_from_memory(
        env: &Environment,
        bytes: &[u8],
        intra_threads: usize,
        label: &str,
    ) -> Result<Session, EmbedError> {
        Session::builder(env)
            .map_err(|e| EmbedError::Onnx(format!("Session::builder failed: {e}")))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| EmbedError::Onnx(format!("with_optimization_level failed: {e}")))?
            .with_intra_threads(intra_threads)
            .map_err(|e| EmbedError::Onnx(format!("with_intra_threads failed: {e}")))?
            .commit_from_memory(bytes)
            .map_err(|e| EmbedError::Onnx(format!("failed to load ONNX {label} bytes: {e}")))
    }

    struct OnnxInner {
        vision_session: Mutex<Session>,
        text_session: Option<Mutex<Session>>,
        tokenizer: Option<Tokenizer>,
        image_size: usize,
        norm: ImageNormPreset,
        max_tokens: usize,
    }

    /// CPU-only ONNX Runtime embedder supporting vision-only and vision+text encoders.
    #[derive(Clone)]
    pub struct OnnxEmbedder {
        inner: Arc<OnnxInner>,
    }

    impl OnnxEmbedder {
        /// Loads ONNX vision (and optional text + tokenizer) models from filesystem paths.
        pub fn from_config(cfg: OnnxEmbedderConfig) -> Result<Self, EmbedError> {
            cfg.validate()?;
            let env = init_ort_environment(cfg.dylib_path.as_deref())?;
            let vision_session =
                build_session_from_file(&env, &cfg.vision_model_path, cfg.intra_threads)?;

            let (text_session, tokenizer) = match (&cfg.text_model_path, &cfg.tokenizer_path) {
                (Some(tp), Some(tok_p)) => {
                    let sess = build_session_from_file(&env, tp, cfg.intra_threads)?;
                    let tok = Tokenizer::from_file(tok_p).map_err(|e| {
                        EmbedError::Onnx(format!(
                            "failed to load tokenizer '{}': {e}",
                            tok_p.display()
                        ))
                    })?;
                    (Some(Mutex::new(sess)), Some(tok))
                }
                _ => (None, None),
            };

            Ok(Self {
                inner: Arc::new(OnnxInner {
                    vision_session: Mutex::new(vision_session),
                    text_session,
                    tokenizer,
                    image_size: cfg.image_size,
                    norm: cfg.norm,
                    max_tokens: cfg.max_tokens,
                }),
            })
        }

        /// Loads ONNX vision (and optional text + tokenizer) models directly from memory buffers.
        pub fn from_memory(
            cfg: OnnxEmbedderConfig,
            vision_bytes: &[u8],
            text_bytes: Option<&[u8]>,
            tokenizer_json: Option<&[u8]>,
        ) -> Result<Self, EmbedError> {
            if text_bytes.is_some() && tokenizer_json.is_none() {
                return Err(EmbedError::Onnx(
                    "ONNX text model bytes provided without tokenizer JSON".to_string(),
                ));
            }
            let env = init_ort_environment(cfg.dylib_path.as_deref())?;
            let vision_session =
                build_session_from_memory(&env, vision_bytes, cfg.intra_threads, "vision")?;

            let (text_session, tokenizer) = match (text_bytes, tokenizer_json) {
                (Some(tb), Some(tok_bytes)) => {
                    let sess = build_session_from_memory(&env, tb, cfg.intra_threads, "text")?;
                    let tok = Tokenizer::from_bytes(tok_bytes).map_err(|e| {
                        EmbedError::Onnx(format!("failed to parse tokenizer JSON: {e}"))
                    })?;
                    (Some(Mutex::new(sess)), Some(tok))
                }
                _ => (None, None),
            };

            Ok(Self {
                inner: Arc::new(OnnxInner {
                    vision_session: Mutex::new(vision_session),
                    text_session,
                    tokenizer,
                    image_size: cfg.image_size,
                    norm: cfg.norm,
                    max_tokens: cfg.max_tokens,
                }),
            })
        }

        pub fn is_multimodal(&self) -> bool {
            self.inner.text_session.is_some()
        }

        fn run_vision_sync(&self, frame: &FrameRecord) -> Result<Vec<f32>, EmbedError> {
            let sz = self.inner.image_size;
            let nchw = preprocess_frame_to_nchw_rgb(frame, sz, self.inner.norm);
            let tensor = Tensor::from_array(([1_usize, 3, sz, sz], nchw))
                .map_err(|e| EmbedError::Onnx(format!("failed to build vision tensor: {e}")))?;

            let (shape, data) = {
                let mut session = self
                    .inner
                    .vision_session
                    .lock()
                    .map_err(|_| EmbedError::Onnx("vision session mutex poisoned".to_string()))?;
                let input_name = session
                    .inputs()
                    .first()
                    .map(|o| o.name().to_string())
                    .unwrap_or_else(|| "pixel_values".to_string());
                let outputs = session
                    .run(vec![(input_name, SessionInputValue::from(tensor))])
                    .map_err(|e| EmbedError::Onnx(format!("ONNX vision inference failed: {e}")))?;
                if outputs.len() == 0 {
                    return Err(EmbedError::InvalidResponse(
                        "ONNX vision session returned 0 outputs".to_string(),
                    ));
                }
                let (shape, slice) = outputs[0].try_extract_tensor::<f32>().map_err(|e| {
                    EmbedError::InvalidResponse(format!(
                        "failed to extract f32 vision output tensor: {e}"
                    ))
                })?;
                (shape.to_vec(), slice.to_vec())
            };

            let pooled = pool_sequence_output(&shape, &data, None)?;
            adapt_embedding_to_768(&pooled)
        }

        fn run_text_sync(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
            let (Some(text_mutex), Some(tokenizer)) =
                (&self.inner.text_session, &self.inner.tokenizer)
            else {
                return Err(EmbedError::Onnx(
                    "text inference requested on vision-only OnnxEmbedder".to_string(),
                ));
            };

            let encoding = tokenizer
                .encode(text, true)
                .map_err(|e| EmbedError::Onnx(format!("tokenizer encode failed: {e}")))?;
            let max_len = self.inner.max_tokens.max(1);
            let mut ids: Vec<i64> = encoding
                .get_ids()
                .iter()
                .take(max_len)
                .map(|&v| i64::from(v))
                .collect();
            let mut mask: Vec<i64> = encoding
                .get_attention_mask()
                .iter()
                .take(max_len)
                .map(|&v| i64::from(v))
                .collect();
            let mut type_ids: Vec<i64> = encoding
                .get_type_ids()
                .iter()
                .take(max_len)
                .map(|&v| i64::from(v))
                .collect();
            if ids.is_empty() {
                ids.push(0);
                mask.push(1);
                type_ids.push(0);
            }
            if mask.len() != ids.len() {
                mask.resize(ids.len(), 1);
            }
            if type_ids.len() != ids.len() {
                type_ids.resize(ids.len(), 0);
            }
            let seq_len = ids.len();

            let (shape, data) = {
                let mut session = text_mutex
                    .lock()
                    .map_err(|_| EmbedError::Onnx("text session mutex poisoned".to_string()))?;
                let input_names: Vec<String> = session
                    .inputs()
                    .iter()
                    .map(|o| o.name().to_string())
                    .collect();

                let mut input_pairs: Vec<(String, SessionInputValue<'static>)> = Vec::new();
                for name in &input_names {
                    let lower = name.to_ascii_lowercase();
                    if lower.contains("mask") {
                        let t = Tensor::from_array(([1_usize, seq_len], mask.clone())).map_err(
                            |e| EmbedError::Onnx(format!("attention_mask tensor error: {e}")),
                        )?;
                        input_pairs.push((name.clone(), SessionInputValue::from(t)));
                    } else if lower.contains("type") || lower.contains("segment") {
                        let t = Tensor::from_array(([1_usize, seq_len], type_ids.clone()))
                            .map_err(|e| {
                                EmbedError::Onnx(format!("token_type_ids tensor error: {e}"))
                            })?;
                        input_pairs.push((name.clone(), SessionInputValue::from(t)));
                    } else {
                        let t = Tensor::from_array(([1_usize, seq_len], ids.clone())).map_err(
                            |e| EmbedError::Onnx(format!("input_ids tensor error: {e}")),
                        )?;
                        input_pairs.push((name.clone(), SessionInputValue::from(t)));
                    }
                }
                if input_pairs.is_empty() {
                    let t = Tensor::from_array(([1_usize, seq_len], ids.clone()))
                        .map_err(|e| EmbedError::Onnx(format!("input_ids tensor error: {e}")))?;
                    input_pairs.push(("input_ids".to_string(), SessionInputValue::from(t)));
                }

                let outputs = session
                    .run(input_pairs)
                    .map_err(|e| EmbedError::Onnx(format!("ONNX text inference failed: {e}")))?;
                if outputs.len() == 0 {
                    return Err(EmbedError::InvalidResponse(
                        "ONNX text session returned 0 outputs".to_string(),
                    ));
                }
                let (shape, slice) = outputs[0].try_extract_tensor::<f32>().map_err(|e| {
                    EmbedError::InvalidResponse(format!(
                        "failed to extract f32 text output tensor: {e}"
                    ))
                })?;
                (shape.to_vec(), slice.to_vec())
            };

            let pooled = pool_sequence_output(&shape, &data, Some(&mask))?;
            adapt_embedding_to_768(&pooled)
        }
    }

    impl Embedder for OnnxEmbedder {
        fn name(&self) -> &'static str {
            if self.is_multimodal() {
                "onnx-multimodal"
            } else {
                "onnx-vision"
            }
        }

        fn embed_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
            Box::pin(async move {
                if !self.is_multimodal() {
                    return LocalMultimodalEmbedder.embed_text(text).await;
                }
                let this = self.clone();
                let owned = text.to_string();
                task::spawn_blocking(move || this.run_text_sync(&owned))
                    .await
                    .map_err(|e| EmbedError::Onnx(format!("blocking text task failed: {e}")))?
            })
        }

        fn embed_frame<'a>(
            &'a self,
            frame: &'a FrameRecord,
            _series_text: &'a str,
        ) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
            Box::pin(async move {
                let this = self.clone();
                let owned_frame = frame.clone();
                task::spawn_blocking(move || this.run_vision_sync(&owned_frame))
                    .await
                    .map_err(|e| EmbedError::Onnx(format!("blocking vision task failed: {e}")))?
            })
        }

        fn embed_series<'a>(
            &'a self,
            series: &'a SeriesRecord,
            frames: &'a [FrameRecord],
        ) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
            Box::pin(async move {
                let text = if series.searchable_text.trim().is_empty() {
                    series.series_description.clone()
                } else {
                    series.searchable_text.clone()
                };
                let sampled: Vec<FrameRecord> = if frames.is_empty() {
                    Vec::new()
                } else {
                    let count = frames.len().min(MAX_SERIES_SAMPLE_FRAMES);
                    (0..count)
                        .map(|s_idx| {
                            let f_idx = (s_idx * frames.len()) / count;
                            frames[f_idx].clone()
                        })
                        .collect()
                };

                let this = self.clone();
                task::spawn_blocking(move || {
                    let mut vision_vecs = Vec::with_capacity(sampled.len());
                    for f in &sampled {
                        vision_vecs.push(this.run_vision_sync(f)?);
                    }
                    if this.is_multimodal() {
                        let t_vec = if text.trim().is_empty() {
                            None
                        } else {
                            Some(this.run_text_sync(&text)?)
                        };
                        Ok(compose_multimodal_series_vector(
                            t_vec.as_deref(),
                            &vision_vecs,
                        ))
                    } else {
                        Ok(compose_vision_only_series_vector(&text, &vision_vecs))
                    }
                })
                .await
                .map_err(|e| EmbedError::Onnx(format!("blocking series task failed: {e}")))?
            })
        }
    }
}

#[cfg(feature = "onnx")]
pub use runtime::{init_ort_environment, OnnxEmbedder};
