"""Python / AI ecosystem interop package for tomo datasets."""

from tomo_embed.dataset import (
    LanceCohortDataset,
    assign_patient_split,
    assign_patient_splits,
    decode_cohort_tags,
)
from tomo_embed.embedders import (
    EMBEDDING_DIM,
    PIXEL_DIMS,
    TEXT_DIMS,
    BioMedClipEmbedder,
    OpenAICompatibleEmbedder,
    RadiomicsEmbedder,
    l2_normalize,
)
from tomo_embed.loader import (
    decode_frame_pixels,
    iter_lance_frames,
    list_lance_versions,
    load_cohort_manifest,
    open_lance_dataset,
    window_to_uint8,
)
from tomo_embed.writer import (
    UpdateReport,
    invalidate_server_cache,
    update_embeddings,
)

__version__ = "0.10.0"

__all__ = [
    "EMBEDDING_DIM",
    "PIXEL_DIMS",
    "TEXT_DIMS",
    "BioMedClipEmbedder",
    "LanceCohortDataset",
    "OpenAICompatibleEmbedder",
    "RadiomicsEmbedder",
    "UpdateReport",
    "__version__",
    "assign_patient_split",
    "assign_patient_splits",
    "decode_cohort_tags",
    "decode_frame_pixels",
    "invalidate_server_cache",
    "iter_lance_frames",
    "l2_normalize",
    "list_lance_versions",
    "load_cohort_manifest",
    "open_lance_dataset",
    "update_embeddings",
    "window_to_uint8",
]
