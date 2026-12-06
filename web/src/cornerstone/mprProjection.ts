export type MprProjectionMode = 'composite' | 'mip' | 'minip' | 'average';

export const MPR_PROJECTION_MODES: readonly MprProjectionMode[] = [
  'composite',
  'mip',
  'minip',
  'average',
];

export const DEFAULT_MPR_SLAB_THICKNESS_MM = 15;
export const MIN_MPR_SLAB_THICKNESS_MM = 1;
export const MAX_MPR_SLAB_THICKNESS_MM = 50;

export function clampSlabThicknessMm(value: number): number {
  if (!Number.isFinite(value)) {
    return DEFAULT_MPR_SLAB_THICKNESS_MM;
  }
  const rounded = Math.round(value);
  return Math.min(MAX_MPR_SLAB_THICKNESS_MM, Math.max(MIN_MPR_SLAB_THICKNESS_MM, rounded));
}

export function isSlabProjectionMode(mode: MprProjectionMode): boolean {
  return mode !== 'composite';
}

export function getMprProjectionLabel(mode: MprProjectionMode): string {
  switch (mode) {
    case 'composite':
      return 'Composite (Thin)';
    case 'mip':
      return 'MIP (Max Intensity)';
    case 'minip':
      return 'MinIP (Min Intensity)';
    case 'average':
      return 'Average (AvgIP)';
  }
}
