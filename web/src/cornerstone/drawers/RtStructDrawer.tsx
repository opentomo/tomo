import type { Dispatch, MutableRefObject, SetStateAction } from 'react';
import type { RenderingEngine, Types } from '@cornerstonejs/core';
import type { FrameDescriptor, RtStructSummary } from '../../api/client';

interface RtStructDrawerProps {
  frames: FrameDescriptor[];
  rtstructs: RtStructSummary[];
  hiddenRtRois: Record<string, boolean>;
  setHiddenRtRois: Dispatch<SetStateAction<Record<string, boolean>>>;
  rtFillOpacity: number;
  setRtFillOpacity: (v: number) => void;
  engineRef: MutableRefObject<RenderingEngine | null>;
  onSetSliceIndex: (idx: number) => void;
  onClose: () => void;
}

export function RtStructDrawer({
  frames,
  rtstructs,
  hiddenRtRois,
  setHiddenRtRois,
  rtFillOpacity,
  setRtFillOpacity,
  engineRef,
  onSetSliceIndex,
  onClose,
}: RtStructDrawerProps) {
  return (
          <aside className="similar-panel scroller rtstruct-drawer" aria-label="RT Structure Sets">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">RT Structure Sets</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              DICOM PS3.3 RTSTRUCT (`1.2.840.10008.5.1.4.1.1.481.3`) 3D ROI contour overlays.
            </p>
            <div className="field-group">
              <label htmlFor="rt-fill-opacity" className="similar-panel-sub">
                Contour Fill Opacity ({Math.round(rtFillOpacity * 100)}%)
              </label>
              <input
                id="rt-fill-opacity"
                type="range"
                min={0}
                max={60}
                step={2}
                value={Math.round(rtFillOpacity * 100)}
                onChange={(e) => setRtFillOpacity(Number(e.target.value) / 100)}
              />
            </div>
            {rtstructs.length === 0 ? (
              <p className="similar-status">No RT Structure Sets linked to this series yet.</p>
            ) : (
              rtstructs.map((rs) => (
                <section key={rs.rt_sop_instance_uid} className="rtstruct-group">
                  <h3 className="similar-panel-title">
                    {rs.structure_set_label}
                    {rs.structure_set_date ? ` · ${rs.structure_set_date}` : ''}
                  </h3>
                  <ul className="gsps-list">
                    {rs.rois.map((roi) => {
                      const roiKey = `${rs.rt_sop_instance_uid}:${roi.roi_number}`;
                      const visible = !hiddenRtRois[roiKey];
                      const firstContour = roi.contours[0];
                      const targetSliceIdx = (() => {
                        if (!firstContour || frames.length === 0) return -1;
                        if (firstContour.referenced_sop_instance_uid) {
                          const bySop = frames.findIndex(
                            (f) => f.sop_instance_uid === firstContour.referenced_sop_instance_uid,
                          );
                          if (bySop >= 0) return bySop;
                        }
                        if (firstContour.z_mm != null) {
                          let bestIdx = 0;
                          let bestDist = Infinity;
                          frames.forEach((f, idx) => {
                            const d = Math.abs(f.ipp_z - firstContour.z_mm!);
                            if (d < bestDist) {
                              bestDist = d;
                              bestIdx = idx;
                            }
                          });
                          return bestIdx;
                        }
                        return -1;
                      })();
                      return (
                        <li key={roiKey} className="gsps-item">
                          <div className="gsps-item-head">
                            <label className="gsps-checkbox-row">
                              <input
                                type="checkbox"
                                checked={visible}
                                onChange={(e) =>
                                  setHiddenRtRois((prev) => ({
                                    ...prev,
                                    [roiKey]: !e.target.checked,
                                  }))
                                }
                              />
                              <span
                                className="rtstruct-roi-swatch"
                                aria-hidden="true"
                                style={{
                                  backgroundColor: `rgb(${roi.display_color_rgb[0]}, ${roi.display_color_rgb[1]}, ${roi.display_color_rgb[2]})`,
                                }}
                              />
                              <strong>{roi.roi_name}</strong>
                              <span className="rtstruct-roi-badge">
                                {roi.roi_interpreted_type}
                              </span>
                            </label>
                            {targetSliceIdx >= 0 && (
                              <button
                                type="button"
                                className="btn"
                                onClick={() => {
                                  onSetSliceIndex(targetSliceIdx);
                                  const vp = engineRef.current?.getViewport(
                                    'STACK_AXIAL',
                                  ) as Types.IStackViewport | undefined;
                                  if (vp) {
                                    void vp.setImageIdIndex(targetSliceIdx);
                                  }
                                }}
                              >
                                Jump
                              </button>
                            )}
                          </div>
                          <div className="similar-panel-sub">
                            {roi.contour_count} contour(s) · {roi.point_count} pt(s)
                            {roi.roi_description ? ` · ${roi.roi_description}` : ''}
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                </section>
              ))
            )}
          </aside>

  );
}
