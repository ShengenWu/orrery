/* Pure OHLCV calculations. All output columns align with the input bars.
 * null is whitespace. Non-finite/missing inputs break their dependent window
 * or recurrence; seeds require a fresh run of consecutive values.
 */
(function (root) {
  'use strict';

  const valid = Number.isFinite;
  const value = number => valid(number) ? number : null;
  const blank = length => Array(length).fill(null);

  // Partition each contiguous run into blocks of n. A window is the current
  // block's prefix plus the previous block's suffix. Combine their centered
  // moments in O(1); each sample is also visited once to build the suffixes.
  // This avoids both subtracting large raw moments and long-running drift from
  // repeatedly removing old samples (especially visible on a flat window).
  function moments(values, period, variance = false) {
    const mean = blank(values.length);
    const deviation = variance ? blank(values.length) : null;
    const suffixMeans = Array(period);
    const suffixSquares = variance ? Array(period) : null;
    let hasPreviousBlock = false;
    let count = 0, center = 0, squares = 0;
    values.forEach((sample, index) => {
      if (!valid(sample)) {
        hasPreviousBlock = false;
        count = center = squares = 0;
        return;
      }
      const delta = sample - center;
      center += delta / ++count;
      if (variance) squares += delta * (sample - center);
      if (count === period) {
        mean[index] = center;
        if (variance) deviation[index] = Math.sqrt(squares / period);
        let suffixMean = 0, suffixMoment = 0;
        for (let i = period - 1; i > 0; i--) {
          const old = values[index - (period - 1 - i)];
          const difference = old - suffixMean;
          suffixMean += difference / (period - i);
          suffixMeans[i] = suffixMean;
          if (variance) {
            suffixMoment += difference * (old - suffixMean);
            suffixSquares[i] = suffixMoment;
          }
        }
        hasPreviousBlock = true;
        count = center = squares = 0;
      } else if (hasPreviousBlock) {
        const difference = center - suffixMeans[count];
        mean[index] = suffixMeans[count] + difference * count / period;
        if (variance) {
          const joint = suffixSquares[count] + squares + difference ** 2 * count * (period - count) / period;
          deviation[index] = Math.sqrt(joint / period);
        }
      }
    });
    return { mean, deviation };
  }

  // EMA uses alpha = 2/(n+1); Wilder RMA uses alpha = 1/n.
  // Both are seeded by the arithmetic mean of the first n contiguous samples.
  function exponential(values, period, alpha) {
    let count = 0, state = 0;
    return values.map(sample => {
      if (!valid(sample)) {
        count = state = 0;
        return null;
      }
      if (count < period) {
        state += (sample - state) / ++count;
        return count === period ? state : null;
      }
      state += alpha * (sample - state);
      return state;
    });
  }

  const ema = (values, period) => exponential(values, period, 2 / (period + 1));
  const rma = (values, period) => exponential(values, period, 1 / period);

  // Donchian and RSV include this bar. Maintain monotonic queues of recent
  // highs and lows; a gap resets both queues and the warm-up.
  function channel(bars, period) {
    const upper = blank(bars.length), lower = blank(bars.length);
    const highs = [], lows = [];
    let highHead = 0, lowHead = 0, count = 0;
    bars.forEach(({ high, low }, index) => {
      if (!valid(high) || !valid(low)) {
        highs.length = lows.length = highHead = lowHead = count = 0;
        return;
      }
      if (highs[highHead] === index - period) highHead++;
      if (lows[lowHead] === index - period) lowHead++;
      while (highs.length > highHead && bars[highs[highs.length - 1]].high <= high) highs.pop();
      while (lows.length > lowHead && bars[lows[lows.length - 1]].low >= low) lows.pop();
      if (highHead === period) {
        highs.splice(0, highHead);
        highHead = 0;
      }
      if (lowHead === period) {
        lows.splice(0, lowHead);
        lowHead = 0;
      }
      highs.push(index);
      lows.push(index);
      if (++count >= period) {
        upper[index] = bars[highs[highHead]].high;
        lower[index] = bars[lows[lowHead]].low;
      }
    });
    return { upper, lower };
  }

  // A bar needs H/L/C. At the start of a run the true range is H-L;
  // subsequently it also accounts for both gaps from the previous close.
  function trueRange(bars) {
    return bars.map(({ high, low, close }, index) => {
      if (!valid(high) || !valid(low) || !valid(close)) return null;
      const previous = bars[index - 1];
      if (!previous || !valid(previous.high) || !valid(previous.low) || !valid(previous.close)) return high - low;
      return Math.max(high - low, Math.abs(high - previous.close), Math.abs(low - previous.close));
    });
  }

  function atr(bars, period) {
    return rma(trueRange(bars), period);
  }

  // A zero-volume bar counts toward the period. Any missing H/L/C/volume
  // invalidates its window. A zero total volume produces whitespace.
  function vwap(bars, period) {
    const usable = bars.map(({ high, low, close, volume }) =>
      valid(high) && valid(low) && valid(close) && valid(volume)
    );
    const weighted = bars.map(({ high, low, close, volume }, index) =>
      usable[index] ? (high + low + close) / 3 * volume : null
    );
    let samples = 0, nonzero = 0, total = 0, weights = 0;
    return bars.map(({ volume }, index) => {
      if (!usable[index]) {
        samples = nonzero = total = weights = 0;
        return null;
      }
      if (samples === period) {
        weights -= bars[index - period].volume;
        total -= weighted[index - period];
        if (bars[index - period].volume !== 0) nonzero--;
        samples--;
      }
      if (nonzero === 0) total = weights = 0;
      weights += volume;
      total += weighted[index];
      if (volume !== 0) nonzero++;
      return ++samples === period && weights !== 0 ? total / weights : null;
    });
  }

  // SuperTrend seeds as down (upper band) on the first ATR. Each final band
  // locks against its previous value unless the previous close broke it.
  // Flip on a strict close through the current active band; equality holds.
  function supertrend(bars, period, multiplier) {
    const averages = atr(bars, period);
    const direction = blank(bars.length);
    let upper = null, lower = null, trend = -1;
    const line = averages.map((average, index) => {
      if (!valid(average)) {
        upper = lower = null;
        trend = -1;
        return null;
      }
      const { high, low, close } = bars[index];
      const midpoint = (high + low) / 2;
      const basicUpper = midpoint + multiplier * average;
      const basicLower = midpoint - multiplier * average;
      if (upper === null) {
        upper = basicUpper;
        lower = basicLower;
      } else {
        const previousClose = bars[index - 1].close;
        if (basicUpper < upper || previousClose > upper) upper = basicUpper;
        if (basicLower > lower || previousClose < lower) lower = basicLower;
        if (trend === -1 && close > upper) trend = 1;
        else if (trend === 1 && close < lower) trend = -1;
      }
      direction[index] = trend;
      return trend === 1 ? lower : upper;
    });
    return { line, direction };
  }

  // DIF starts at the slow EMA seed; DEA starts after signal contiguous DIFs.
  // The histogram is the unscaled difference DIF - DEA.
  function macd(closes, fast, slow, signal) {
    const slowLine = ema(closes, slow);
    const dif = ema(closes, fast).map((speed, index) => valid(slowLine[index]) ? speed - slowLine[index] : null);
    const dea = ema(dif, signal);
    const histogram = dif.map((sample, index) => valid(dea[index]) ? sample - dea[index] : null);
    return { dif, dea, histogram };
  }

  // RSI seeds on n close-to-close changes (n+1 bars). Flat is neutral (50),
  // and a positive gain with zero loss gives 100.
  function rsi(closes, period) {
    const changes = closes.map((close, index) => valid(close) && valid(closes[index - 1]) ? close - closes[index - 1] : null);
    const gains = rma(changes.map(change => valid(change) ? Math.max(change, 0) : null), period);
    const losses = rma(changes.map(change => valid(change) ? Math.max(-change, 0) : null), period);
    return gains.map((gain, index) => {
      if (!valid(gain)) return null;
      const loss = losses[index];
      if (loss === 0) return gain === 0 ? 50 : 100;
      return 100 * gain / (gain + loss);
    });
  }

  // RSV is neutral (50) on a flat window. Start K and D at 50 before the
  // first RSV and after a gap; smooth K with m1, D with m2 and leave J unclipped.
  function kdj(bars, period, m1, m2) {
    const { upper, lower } = channel(bars, period);
    const k = blank(bars.length), d = blank(bars.length), j = blank(bars.length);
    let lastK = 50, lastD = 50;
    bars.forEach(({ close }, index) => {
      if (!valid(close) || !valid(upper[index])) {
        lastK = lastD = 50;
        return;
      }
      const spread = upper[index] - lower[index];
      const rsv = spread === 0 ? 50 : 100 * (close - lower[index]) / spread;
      lastK = ((m1 - 1) * lastK + rsv) / m1;
      lastD = ((m2 - 1) * lastD + lastK) / m2;
      k[index] = lastK;
      d[index] = lastD;
      j[index] = 3 * lastK - 2 * lastD;
    });
    return { k, d, j };
  }

  function calculate(bars, kind, { period, mult, fast, slow, signal, m1, m2 }) {
    switch (kind) {
      case 'sma': return { line: moments(bars.map(bar => bar.close), period).mean };
      case 'ema': return { line: ema(bars.map(bar => bar.close), period) };
      case 'boll': {
        const { mean: middle, deviation } = moments(bars.map(bar => bar.close), period, true);
        return {
          middle,
          upper: middle.map((sample, index) => valid(sample) ? sample + mult * deviation[index] : null),
          lower: middle.map((sample, index) => valid(sample) ? sample - mult * deviation[index] : null),
        };
      }
      case 'donchian': {
        const { upper, lower } = channel(bars, period);
        return { upper, lower, middle: upper.map((sample, index) => valid(sample) ? (sample + lower[index]) / 2 : null) };
      }
      case 'vwap': return { line: vwap(bars, period) };
      case 'supertrend': return supertrend(bars, period, mult);
      case 'volume': {
        const volume = bars.map(bar => value(bar.volume));
        return { volume, fast: moments(volume, fast).mean, slow: moments(volume, slow).mean };
      }
      case 'macd': return macd(bars.map(bar => bar.close), fast, slow, signal);
      case 'rsi': return { line: rsi(bars.map(bar => bar.close), period) };
      case 'atr': return { line: atr(bars, period) };
      case 'kdj': return kdj(bars, period, m1, m2);
    }
  }

  // One cache per chart, scoped to its current bundle (including frequency).
  // Instance IDs, visibility, and chart viewport never enter the math key.
  function createCache() {
    let generation;
    const results = new Map();
    return (bars, bundleGeneration, kind, params, split) => {
      if (generation !== bundleGeneration) {
        generation = bundleGeneration;
        results.clear();
      }
      const key = JSON.stringify([kind, Object.entries(params).sort()]);
      if (!results.has(key)) {
        if (split) {
          const first = calculate(bars.slice(0, split), kind, params);
          const last = calculate(bars.slice(split), kind, params);
          for (const column of Object.keys(first)) first[column] = first[column].concat(last[column]);
          results.set(key, first);
        } else {
          results.set(key, calculate(bars, kind, params));
        }
      }
      return results.get(key);
    };
  }

  root.IndicatorMath = { calculate, createCache };
})(globalThis);
