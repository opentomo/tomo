import { useEffect, useRef, useState } from 'react';
import {
  fetchWsiPyramid,
  fetchWsiTileBlob,
  type SeriesSummary,
  type WsiPyramidDescriptor,
} from '../api/client';

interface WsiViewerPanelProps {
  series: SeriesSummary;
}

export function WsiViewerPanel({ series }: WsiViewerPanelProps) {
  const [pyramid, setPyramid] = useState<WsiPyramidDescriptor | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [levelIdx, setLevelIdx] = useState<number>(0);
  const [zoom, setZoom] = useState<number>(1);
  const [pan, setPan] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const [tileUrls, setTileUrls] = useState<Record<string, string>>({});
  const dragRef = useRef<{ x: number; y: number; px: number; py: number } | null>(null);
  const urlsRef = useRef<Map<string, string>>(new Map());

  useEffect(() => {
    let cancelled = false;
    setPyramid(null);
    setError(null);
    setLevelIdx(0);
    setZoom(1);
    setPan({ x: 0, y: 0 });
    for (const url of urlsRef.current.values()) {
      URL.revokeObjectURL(url);
    }
    urlsRef.current.clear();
    setTileUrls({});

    fetchWsiPyramid(series.study_instance_uid, series.series_instance_uid)
      .then((desc) => {
        if (cancelled) return;
        setPyramid(desc);
        // Default to coarsest overview level for fast initial paint
        setLevelIdx(Math.max(0, desc.levels.length - 1));
      })
      .catch((err) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : 'Failed loading WSI pyramid');
        }
      });

    return () => {
      cancelled = true;
      for (const url of urlsRef.current.values()) {
        URL.revokeObjectURL(url);
      }
      urlsRef.current.clear();
    };
  }, [series.study_instance_uid, series.series_instance_uid]);

  const activeLevel = pyramid?.levels[levelIdx] ?? null;

  useEffect(() => {
    if (!activeLevel) return;
    let cancelled = false;

    async function loadLevelTiles() {
      const lvl = activeLevel!;
      const maxTiles = 64;
      let count = 0;
      const updates: Record<string, string> = {};
      for (let row = 0; row < lvl.tiles_y && count < maxTiles; row++) {
        for (let col = 0; col < lvl.tiles_x && count < maxTiles; col++) {
          count += 1;
          const key = `${lvl.level_index}:${col}:${row}`;
          if (urlsRef.current.has(key)) {
            updates[key] = urlsRef.current.get(key)!;
            continue;
          }
          try {
            const blob = await fetchWsiTileBlob(
              series.study_instance_uid,
              series.series_instance_uid,
              lvl.level_index,
              col,
              row,
              'jpeg',
            );
            if (cancelled || !blob) continue;
            const url = URL.createObjectURL(blob);
            urlsRef.current.set(key, url);
            updates[key] = url;
          } catch {
            // Skip missing/failed tile so remaining pyramid stays interactive
          }
        }
      }
      if (!cancelled && Object.keys(updates).length > 0) {
        setTileUrls((prev) => ({ ...prev, ...updates }));
      }
    }

    void loadLevelTiles();
    return () => {
      cancelled = true;
    };
  }, [activeLevel, series.study_instance_uid, series.series_instance_uid]);

  const handleReset = () => {
    setZoom(1);
    setPan({ x: 0, y: 0 });
  };

  return (
    <section className="wsi-viewer-panel" aria-label="Whole-Slide Imaging Pyramid Viewer">
      <div className="wsi-toolbar" role="toolbar" aria-label="WSI controls">
        <div className="toolbar-group">
          <strong>{series.series_description || 'Whole-Slide Image'}</strong>
          {pyramid && (
            <span className="similar-panel-sub">
              {pyramid.base_width.toLocaleString()}×{pyramid.base_height.toLocaleString()} px ·{' '}
              {pyramid.levels.length} level(s)
            </span>
          )}
        </div>
        <div className="toolbar-group">
          {pyramid?.levels.map((lvl) => (
            <button
              key={lvl.sop_instance_uid}
              type="button"
              className="btn"
              aria-pressed={lvl.level_index === levelIdx}
              onClick={() => setLevelIdx(lvl.level_index)}
            >
              L{lvl.level_index} ({lvl.downsample >= 1 ? `1/${lvl.downsample.toFixed(0)}` : '1'}×)
            </button>
          ))}
        </div>
        <div className="toolbar-group">
          <button
            type="button"
            className="btn"
            aria-label="Zoom out"
            onClick={() => setZoom((z) => Math.max(0.25, z / 1.4))}
          >
            −
          </button>
          <span className="similar-panel-sub">{Math.round(zoom * 100)}%</span>
          <button
            type="button"
            className="btn"
            aria-label="Zoom in"
            onClick={() => setZoom((z) => Math.min(8, z * 1.4))}
          >
            +
          </button>
          <button type="button" className="btn" onClick={handleReset}>
            Reset
          </button>
        </div>
      </div>

      {error ? (
        <div role="alert" className="tag-error-msg">
          {error}
        </div>
      ) : !activeLevel ? (
        <p className="similar-status">Loading whole-slide pyramid metadata…</p>
      ) : (
        <div
          className="wsi-stage"
          onPointerDown={(e) => {
            dragRef.current = { x: e.clientX, y: e.clientY, px: pan.x, py: pan.y };
            e.currentTarget.setPointerCapture(e.pointerId);
          }}
          onPointerMove={(e) => {
            if (!dragRef.current) return;
            setPan({
              x: dragRef.current.px + (e.clientX - dragRef.current.x),
              y: dragRef.current.py + (e.clientY - dragRef.current.y),
            });
          }}
          onPointerUp={() => {
            dragRef.current = null;
          }}
          onWheel={(e) => {
            e.preventDefault();
            const factor = e.deltaY < 0 ? 1.15 : 1 / 1.15;
            setZoom((z) => Math.min(8, Math.max(0.25, z * factor)));
          }}
        >
          <div
            className="wsi-canvas"
            style={{
              width: activeLevel.total_width,
              height: activeLevel.total_height,
              transform: `translate(${pan.x}px, ${pan.y}px) scale(${zoom})`,
            }}
          >
            {Array.from({ length: activeLevel.tiles_y }).map((_, row) =>
              Array.from({ length: activeLevel.tiles_x }).map((__, col) => {
                const key = `${activeLevel.level_index}:${col}:${row}`;
                const url = tileUrls[key];
                if (!url) return null;
                return (
                  <img
                    key={key}
                    src={url}
                    alt={`WSI tile L${activeLevel.level_index} (${col},${row})`}
                    className="wsi-tile"
                    draggable={false}
                    style={{
                      left: col * activeLevel.tile_width,
                      top: row * activeLevel.tile_height,
                      width: activeLevel.tile_width,
                      height: activeLevel.tile_height,
                    }}
                  />
                );
              }),
            )}
          </div>
          <div className="viewport-hud">
            SM · L{activeLevel.level_index} ({activeLevel.total_width}×{activeLevel.total_height}) ·{' '}
            {activeLevel.tiles_x}×{activeLevel.tiles_y} tiles · {activeLevel.dimension_organization_type}
          </div>
        </div>
      )}
    </section>
  );
}
