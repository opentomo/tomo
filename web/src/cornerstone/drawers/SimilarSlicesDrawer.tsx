import type { FrameDescriptor, SimilarFrameHit } from '../../api/client';

interface SimilarSlicesDrawerProps {
  activeFrame: FrameDescriptor | undefined;
  sliceIndex: number;
  similarLoading: boolean;
  similarError: string | null;
  similarHits: SimilarFrameHit[];
  onSelectHit: (hit: SimilarFrameHit) => Promise<void>;
  onClose: () => void;
}

export function SimilarSlicesDrawer({
  activeFrame,
  sliceIndex,
  similarLoading,
  similarError,
  similarHits,
  onSelectHit,
  onClose,
}: SimilarSlicesDrawerProps) {
  return (
          <aside className="similar-panel scroller" aria-label="Similar Slices">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Similar Slices</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              768-d Lance cosine KNN from Slice #{activeFrame?.instance_number ?? sliceIndex + 1}
            </p>
            {similarError && (
              <div role="alert" className="similar-status">
                {similarError}
              </div>
            )}
            {!similarLoading && !similarError && similarHits.length === 0 && (
              <p className="similar-status">No similar slices indexed.</p>
            )}
            <ul className="similar-list">
              {similarHits.map((hit) => (
                <li key={`${hit.series_instance_uid}:${hit.sop_instance_uid}:${hit.frame_number}`}>
                  <button
                    type="button"
                    className="similar-hit-btn"
                    onClick={() => void onSelectHit(hit)}
                  >
                    <div className="similar-hit-top">
                      <span className="similar-hit-label">
                        [{hit.modality}] Slice #{hit.instance_number}
                      </span>
                      <span className="similar-score-badge">
                        {(Math.max(0, hit.similarity) * 100).toFixed(1)}%
                      </span>
                    </div>
                    <div className="similar-hit-meta">
                      z = {hit.ipp_z.toFixed(1)} mm · {hit.series_description}
                    </div>
                  </button>
                </li>
              ))}
            </ul>
          </aside>

  );
}
