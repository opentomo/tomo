import type { SeriesSummary } from '../api/client';
import type { MprProjectionMode } from './mprProjection';
import type { Volume3dPresetId } from './volume3d';

export type HangingProtocolViewMode = 'stack' | 'mpr' | 'vr';

export interface HangingProtocol {
  id: string;
  name: string;
  description: string;
  viewMode: HangingProtocolViewMode;
  windowPresetId: string;
  mprProjection?: MprProjectionMode;
  vrPreset?: Volume3dPresetId;
  enableSegOverlay: boolean;
  openReportsDrawer: boolean;
  requiresVolumetric: boolean;
  modalities?: string[];
}

export const BUILT_IN_HANGING_PROTOCOLS: readonly HangingProtocol[] = [
  {
    id: 'ct-chest-oncology',
    name: 'CT Chest Oncology',
    description: 'Lung window (-600/1500), SEG overlay active, Clinical Reports open',
    viewMode: 'stack',
    windowPresetId: 'lung',
    enableSegOverlay: true,
    openReportsDrawer: true,
    requiresVolumetric: false,
    modalities: ['CT'],
  },
  {
    id: 'ct-chest-vr',
    name: 'CT Chest 3D VR',
    description: '3D Volume Rendering with CT Pulmonary Vessels transfer preset',
    viewMode: 'vr',
    windowPresetId: 'lung',
    vrPreset: 'CT-Pulmonary-Arteries',
    enableSegOverlay: false,
    openReportsDrawer: false,
    requiresVolumetric: true,
    modalities: ['CT'],
  },
  {
    id: 'ct-bone-vr',
    name: 'CT Bone 3D VR',
    description: '3D Volume Rendering with CT Bone cortical surface transfer preset',
    viewMode: 'vr',
    windowPresetId: 'bone',
    vrPreset: 'CT-Bone',
    enableSegOverlay: false,
    openReportsDrawer: false,
    requiresVolumetric: true,
    modalities: ['CT'],
  },
  {
    id: 'mr-brain-neuro',
    name: 'Brain MR Review',
    description: 'MR Brain window (420/850) for neuro-oncology 2D stack review',
    viewMode: 'stack',
    windowPresetId: 'mr-brain',
    enableSegOverlay: true,
    openReportsDrawer: true,
    requiresVolumetric: false,
    modalities: ['MR'],
  },
  {
    id: 'mr-brain-vr',
    name: 'Brain MR 3D VR',
    description: '3D Volume Rendering with MR T2 Brain transfer preset',
    viewMode: 'vr',
    windowPresetId: 'mr-brain',
    vrPreset: 'MR-T2-Brain',
    enableSegOverlay: false,
    openReportsDrawer: false,
    requiresVolumetric: true,
    modalities: ['MR'],
  },
  {
    id: 'default-mpr',
    name: '3D MPR Orthogonal',
    description: 'Tri-planar Axial / Sagittal / Coronal MPR view with DICOM default W/L',
    viewMode: 'mpr',
    windowPresetId: 'auto',
    mprProjection: 'composite',
    enableSegOverlay: false,
    openReportsDrawer: false,
    requiresVolumetric: true,
  },
  {
    id: 'default-stack',
    name: 'Standard 2D Stack',
    description: '2D scrollable stack with DICOM default Window/Level',
    viewMode: 'stack',
    windowPresetId: 'auto',
    enableSegOverlay: false,
    openReportsDrawer: false,
    requiresVolumetric: false,
  },
];

export function matchHangingProtocol(series: SeriesSummary): HangingProtocol {
  const mod = series.modality.trim().toUpperCase();
  const body = series.body_part_examined.trim().toUpperCase();
  const desc = `${series.study_description} ${series.series_description}`.toUpperCase();

  if (
    mod === 'CT' &&
    (body.includes('CHEST') ||
      body.includes('LUNG') ||
      body.includes('THORAX') ||
      desc.includes('LUNG') ||
      desc.includes('CHEST') ||
      desc.includes('NODULE'))
  ) {
    return BUILT_IN_HANGING_PROTOCOLS[0];
  }
  if (mod === 'MR' && (body.includes('BRAIN') || body.includes('HEAD') || desc.includes('BRAIN'))) {
    return BUILT_IN_HANGING_PROTOCOLS[3];
  }
  if (series.is_volumetric && mod === 'CT') {
    return BUILT_IN_HANGING_PROTOCOLS[5];
  }
  return BUILT_IN_HANGING_PROTOCOLS[BUILT_IN_HANGING_PROTOCOLS.length - 1];
}

export function getApplicableProtocols(series: SeriesSummary): HangingProtocol[] {
  const mod = series.modality.trim().toUpperCase();
  return BUILT_IN_HANGING_PROTOCOLS.filter((proto) => {
    if (proto.requiresVolumetric && !series.is_volumetric) {
      return false;
    }
    if (proto.modalities && !proto.modalities.includes(mod)) {
      return false;
    }
    return true;
  });
}
