import type { FrameDescriptor, SeriesSummary } from '../../api/client';
import { type IntensityHistogramResult, windowRangeFraction } from '../histogram';

interface HistogramDrawerProps {
  series: SeriesSummary;
  activeFrame: FrameDescriptor | undefined;
  sliceIndex: number;
  histogramData: IntensityHistogramResult | null;
  hudWc: number;
  hudWw: number;
  onClose: () => void;
}

export function HistogramDrawer({
  series,
  activeFrame,
  sliceIndex,
  histogramData,
  hudWc,
  hudWw,
  onClose,
}: HistogramDrawerProps) {
  return (
          <aside className="similar-panel scroller histogram-panel" aria-label="Intensity Histogram">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">
                {series.modality === 'CT' ? 'HU Histogram' : 'Intensity Histogram'}
              </h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Slice #{activeFrame?.instance_number ?? sliceIndex + 1} · Active W:{hudWw} L:{hudWc}
            </p>
            {histogramData ? (
              <>
                {(() => {
                  const winBand = windowRangeFraction(
                    histogramData.min,
                    histogramData.max,
                    hudWc,
                    hudWw,
                  );
                  const bandX = (winBand.leftPct / 100) * 320;
                  const bandW = (winBand.widthPct / 100) * 320;
                  const barW = 320 / histogramData.bins.length;
                  return (
                    <svg
                      className="histogram-svg"
                      viewBox="0 0 320 110"
                      role="img"
                      aria-label={`${histogramData.unit} distribution from ${histogramData.min.toFixed(0)} to ${histogramData.max.toFixed(0)} ${histogramData.unit}, mean ${histogramData.mean.toFixed(1)}, active window center ${hudWc} width ${hudWw}`}
                    >
                      <rect x={0} y={0} width={320} height={110} fill="#020617" rx={6} />
                      <rect
                        x={bandX}
                        y={6}
                        width={Math.max(2, bandW)}
                        height={98}
                        fill="rgba(56, 189, 248, 0.16)"
                        stroke="#38bdf8"
                        strokeWidth={1}
                        strokeDasharray="3 2"
                      />
                      {histogramData.bins.map((bin) => {
                        const h = Math.max(1, bin.normalizedHeight * 92);
                        return (
                          <rect
                            key={bin.index}
                            x={bin.index * barW}
                            y={104 - h}
                            width={Math.max(1, barW - 0.8)}
                            height={h}
                            fill="#7dd3fc"
                          />
                        );
                      })}
                    </svg>
                  );
                })()}
                <dl className="histogram-stats">
                  <div>
                    <dt>Min / Max</dt>
                    <dd>
                      {histogramData.min.toFixed(0)} / {histogramData.max.toFixed(0)}{' '}
                      {histogramData.unit}
                    </dd>
                  </div>
                  <div>
                    <dt>Mean ± SD</dt>
                    <dd>
                      {histogramData.mean.toFixed(1)} ± {histogramData.stdDev.toFixed(1)}
                    </dd>
                  </div>
                  <div>
                    <dt>P5 – P95</dt>
                    <dd>
                      {histogramData.p5.toFixed(0)} – {histogramData.p95.toFixed(0)}{' '}
                      {histogramData.unit}
                    </dd>
                  </div>
                  <div>
                    <dt>Sampled Pixels</dt>
                    <dd>
                      {histogramData.sampleCount.toLocaleString()} /{' '}
                      {histogramData.totalPixels.toLocaleString()}
                    </dd>
                  </div>
                </dl>
              </>
            ) : (
              <p className="similar-status">
                Pixel distribution unavailable until the active slice image finishes loading.
              </p>
            )}
          </aside>

  );
}
