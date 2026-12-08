export interface HistogramBin {
  index: number;
  start: number;
  end: number;
  count: number;
  normalizedHeight: number;
}

export interface IntensityHistogramResult {
  bins: HistogramBin[];
  min: number;
  max: number;
  mean: number;
  stdDev: number;
  p5: number;
  p95: number;
  sampleCount: number;
  totalPixels: number;
  unit: 'HU' | 'Intensity';
}

export interface HistogramOptions {
  binCount?: number;
  rescaleSlope?: number;
  rescaleIntercept?: number;
  modality?: string;
  maxSamples?: number;
}

export function computeIntensityHistogram(
  pixels: ArrayLike<number>,
  options: HistogramOptions = {},
): IntensityHistogramResult | null {
  const totalPixels = pixels.length ?? 0;
  if (totalPixels === 0) {
    return null;
  }

  const rawBinCount = options.binCount ?? 64;
  const binCount =
    Number.isFinite(rawBinCount) && rawBinCount >= 1
      ? Math.min(256, Math.floor(rawBinCount))
      : 64;
  const rawMaxSamples = options.maxSamples ?? 65536;
  const maxSamples =
    Number.isFinite(rawMaxSamples) && rawMaxSamples >= 1
      ? Math.floor(rawMaxSamples)
      : 65536;
  const slope =
    options.rescaleSlope !== undefined && Number.isFinite(options.rescaleSlope)
      ? options.rescaleSlope
      : 1;
  const intercept =
    options.rescaleIntercept !== undefined && Number.isFinite(options.rescaleIntercept)
      ? options.rescaleIntercept
      : 0;

  const stride = Math.max(1, Math.floor(totalPixels / maxSamples));
  const samples: number[] = [];
  let min = Infinity;
  let max = -Infinity;
  let sum = 0;

  for (let i = 0; i < totalPixels; i += stride) {
    const raw = pixels[i];
    if (!Number.isFinite(raw)) continue;
    const val = raw * slope + intercept;
    if (!Number.isFinite(val)) continue;
    samples.push(val);
    if (val < min) min = val;
    if (val > max) max = val;
    sum += val;
  }

  const sampleCount = samples.length;
  if (sampleCount === 0) {
    return null;
  }

  const mean = sum / sampleCount;
  let sqDiffSum = 0;
  for (let i = 0; i < sampleCount; i += 1) {
    const d = samples[i] - mean;
    sqDiffSum += d * d;
  }
  const stdDev = Math.sqrt(sqDiffSum / sampleCount);

  const sorted = samples.slice().sort((a, b) => a - b);
  const p5Index = Math.min(sampleCount - 1, Math.max(0, Math.floor(0.05 * (sampleCount - 1))));
  const p95Index = Math.min(sampleCount - 1, Math.max(0, Math.floor(0.95 * (sampleCount - 1))));
  const p5 = sorted[p5Index];
  const p95 = sorted[p95Index];

  const counts = new Array<number>(binCount).fill(0);
  const span = max - min;
  if (span === 0) {
    counts[0] = sampleCount;
  } else {
    for (let i = 0; i < sampleCount; i += 1) {
      const ratio = (samples[i] - min) / span;
      const idx = Math.min(binCount - 1, Math.max(0, Math.floor(ratio * binCount)));
      counts[idx] += 1;
    }
  }

  let peakCount = 0;
  for (let i = 0; i < binCount; i += 1) {
    if (counts[i] > peakCount) peakCount = counts[i];
  }

  const step = span / binCount;
  const bins: HistogramBin[] = counts.map((count, index) => ({
    index,
    start: min + index * step,
    end: index === binCount - 1 ? max : min + (index + 1) * step,
    count,
    normalizedHeight: peakCount > 0 ? count / peakCount : 0,
  }));

  return {
    bins,
    min,
    max,
    mean,
    stdDev,
    p5,
    p95,
    sampleCount,
    totalPixels,
    unit: options.modality?.toUpperCase() === 'CT' ? 'HU' : 'Intensity',
  };
}

export function windowRangeFraction(
  min: number,
  max: number,
  wc: number,
  ww: number,
): { leftPct: number; widthPct: number } {
  const span = max - min;
  if (!Number.isFinite(span) || span <= 0 || !Number.isFinite(wc) || !Number.isFinite(ww) || ww <= 0) {
    return { leftPct: 0, widthPct: 100 };
  }
  const winLow = wc - ww / 2;
  const winHigh = wc + ww / 2;
  const clampedLow = Math.max(min, Math.min(max, winLow));
  const clampedHigh = Math.max(min, Math.min(max, winHigh));
  const leftPct = ((clampedLow - min) / span) * 100;
  const rightPct = ((clampedHigh - min) / span) * 100;
  return {
    leftPct: Math.max(0, Math.min(100, leftPct)),
    widthPct: Math.max(0, Math.min(100 - leftPct, rightPct - leftPct)),
  };
}
