import { CINE_FPS_OPTIONS, clampCineFps, type CinePlayMode } from './cine';
import type { ViewMode } from './workspaceUtils';

interface SliceScrubberBarProps {
  viewMode: ViewMode;
  frameCount: number;
  sliceIndex: number;
  cinePlaying: boolean;
  cineFps: number;
  cineMode: CinePlayMode;
  loadStatus: string;
  onToggleCinePlaying: () => void;
  onChangeCineFps: (fps: number) => void;
  onToggleCineMode: () => void;
  onSliceChange: (index: number) => void;
}

export function SliceScrubberBar({
  viewMode,
  frameCount,
  sliceIndex,
  cinePlaying,
  cineFps,
  cineMode,
  loadStatus,
  onToggleCinePlaying,
  onChangeCineFps,
  onToggleCineMode,
  onSliceChange,
}: SliceScrubberBarProps) {
  return (
      <div className="slice-scrubber">
        {(viewMode === 'stack' || viewMode === 'compare') && frameCount > 1 && (
          <>
            <div className="cine-controls" role="group" aria-label="Cine playback controls">
              <button
                type="button"
                className="btn cine-btn"
                aria-pressed={cinePlaying}
                title="Play or pause Cine loop (P)"
                onClick={() => onToggleCinePlaying()}
              >
                {cinePlaying ? 'Pause Cine' : 'Play Cine'}
              </button>
              <select
                aria-label="Cine frame rate"
                className="cine-fps-select"
                value={cineFps}
                onChange={(e) => onChangeCineFps(clampCineFps(Number(e.target.value)))}
              >
                {CINE_FPS_OPTIONS.map((fps) => (
                  <option key={fps} value={fps}>
                    {fps} fps
                  </option>
                ))}
              </select>
              <button
                type="button"
                className="btn cine-btn"
                title="Toggle Cine playback mode (Loop / Boomerang)"
                aria-pressed={cineMode === 'boomerang'}
                onClick={() =>
                  onToggleCineMode()
                }
              >
                {cineMode === 'loop' ? 'Loop' : 'Boomerang'}
              </button>
            </div>
            <label htmlFor="slice-slider">Slice index</label>
            <input
              id="slice-slider"
              className="slice-range"
              type="range"
              min={0}
              max={frameCount - 1}
              value={sliceIndex}
              onChange={(e) => {
                onSliceChange(Number(e.target.value));
              }}
            />
          </>
        )}
        <span role="status" aria-live="polite">
          {loadStatus}
        </span>
      </div>
  );
}
