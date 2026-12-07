export type Volume3dPresetId =
  | 'CT-Bone'
  | 'CT-Pulmonary-Arteries'
  | 'CT-Chest-Contrast-Enhanced'
  | 'CT-Lung'
  | 'CT-AAA'
  | 'CT-Soft-Tissue'
  | 'CT-MIP'
  | 'MR-Default'
  | 'MR-Angio'
  | 'MR-T2-Brain';

export interface Volume3dPreset {
  id: Volume3dPresetId;
  label: string;
  modality: 'CT' | 'MR';
}

export const VOLUME_3D_PRESETS: readonly Volume3dPreset[] = [
  { id: 'CT-Bone', label: 'CT Bone', modality: 'CT' },
  { id: 'CT-Pulmonary-Arteries', label: 'CT Pulmonary Vessels', modality: 'CT' },
  { id: 'CT-Chest-Contrast-Enhanced', label: 'CT Chest Contrast', modality: 'CT' },
  { id: 'CT-Lung', label: 'CT Lung Parenchyma', modality: 'CT' },
  { id: 'CT-AAA', label: 'CT Angiography (AAA)', modality: 'CT' },
  { id: 'CT-Soft-Tissue', label: 'CT Soft Tissue', modality: 'CT' },
  { id: 'CT-MIP', label: 'CT 3D MIP', modality: 'CT' },
  { id: 'MR-Default', label: 'MR Default', modality: 'MR' },
  { id: 'MR-Angio', label: 'MR Angio', modality: 'MR' },
  { id: 'MR-T2-Brain', label: 'MR T2 Brain', modality: 'MR' },
];

export function getVolume3dPresetsForModality(modality: string | undefined): Volume3dPreset[] {
  const norm = modality?.trim().toUpperCase();
  if (norm === 'MR') {
    return VOLUME_3D_PRESETS.filter((p) => p.modality === 'MR');
  }
  if (norm === 'CT') {
    return VOLUME_3D_PRESETS.filter((p) => p.modality === 'CT');
  }
  return [...VOLUME_3D_PRESETS];
}

export function getDefaultVolume3dPreset(
  modality: string | undefined,
  bodyPart: string | undefined,
): Volume3dPresetId {
  const mod = modality?.trim().toUpperCase() ?? '';
  const part = bodyPart?.trim().toUpperCase() ?? '';
  if (mod === 'MR') {
    return part.includes('BRAIN') || part.includes('HEAD') ? 'MR-T2-Brain' : 'MR-Default';
  }
  if (part.includes('CHEST') || part.includes('LUNG') || part.includes('THORAX')) {
    return 'CT-Pulmonary-Arteries';
  }
  if (part.includes('BONE') || part.includes('SPINE') || part.includes('SKULL')) {
    return 'CT-Bone';
  }
  return 'CT-Bone';
}

export function getVolume3dPresetLabel(presetId: Volume3dPresetId): string {
  return VOLUME_3D_PRESETS.find((p) => p.id === presetId)?.label ?? presetId;
}
