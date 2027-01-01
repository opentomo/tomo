import type { GspsTextAnnotation } from '../api/client';

export function GspsOverlayLayer({ annotations }: { annotations: GspsTextAnnotation[] }) {
  if (annotations.length === 0) return null;
  return (
    <div className="gsps-overlay-layer" aria-label="GSPS text annotations">
      {annotations.map((ann, idx) => {
        const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
        const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
        return (
          <span
            key={`${ann.text}-${idx}`}
            className="gsps-overlay-label"
            style={{ left: `${leftPct}%`, top: `${topPct}%` }}
          >
            {ann.text}
          </span>
        );
      })}
    </div>
  );
}
