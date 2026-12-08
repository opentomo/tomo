export type CinePlayMode = 'loop' | 'boomerang';

export const CINE_FPS_OPTIONS = [4, 8, 12, 16, 24] as const;
export const MIN_CINE_FPS = 1;
export const MAX_CINE_FPS = 30;
export const DEFAULT_CINE_FPS = 8;

export function clampCineFps(fps: number): number {
  if (!Number.isFinite(fps)) {
    return DEFAULT_CINE_FPS;
  }
  const rounded = Math.round(fps);
  return Math.min(MAX_CINE_FPS, Math.max(MIN_CINE_FPS, rounded));
}

export function nextCineSliceIndex(
  current: number,
  total: number,
  mode: CinePlayMode,
  direction: 1 | -1,
): { index: number; direction: 1 | -1 } {
  if (!Number.isFinite(total) || total <= 1) {
    return { index: 0, direction: 1 };
  }
  const safeTotal = Math.floor(total);
  const safeCurrent = Number.isFinite(current) ? Math.trunc(current) : 0;
  const clamped = Math.min(safeTotal - 1, Math.max(0, safeCurrent));

  if (mode === 'loop') {
    return {
      index: (clamped + 1) % safeTotal,
      direction: 1,
    };
  }

  const candidate = clamped + direction;
  if (candidate >= safeTotal) {
    return {
      index: safeTotal - 2,
      direction: -1,
    };
  }
  if (candidate < 0) {
    return {
      index: 1,
      direction: 1,
    };
  }
  return {
    index: candidate,
    direction,
  };
}
