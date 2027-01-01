// One axis: its statistics and the closest of 500 known fault signatures.
function references() {
  const all = [];
  for (let j = 0; j < 500; j++) {
    const centre = (j * 37) % 512, width = 4 + (j % 13), r = new Float64Array(512);
    let sum = 0;
    for (let k = 0; k < 512; k++) sum += r[k] = Math.exp(-(((k - centre) / width) ** 2));
    for (let k = 0; k < 512; k++) r[k] /= sum;
    all.push(r);
  }
  return all;
}
function analyse(samples, refs) {
  const n = 1024, re = new Float64Array(n), im = new Float64Array(n);
  let mean = 0, m2 = 0, m4 = 0;
  for (let i = 0; i < n; i++) mean += samples[i];
  mean /= n;
  for (let i = 0; i < n; i++) {
    const d = samples[i] - mean;
    m2 += d * d;
    m4 += d * d * d * d;
    let r = 0;
    for (let b = 0; b < 10; b++) r |= ((i >> b) & 1) << (9 - b);
    re[r] = d * (0.5 - 0.5 * Math.cos((2 * Math.PI * i) / n));
  }
  for (let size = 2; size <= n; size *= 2) {
    const half = size / 2;
    for (let j = 0; j < half; j++) {
      const wr = Math.cos((-2 * Math.PI * j) / size), wi = Math.sin((-2 * Math.PI * j) / size);
      for (let a = j; a < n; a += size) {
        const b = a + half, tr = re[b] * wr - im[b] * wi, ti = re[b] * wi + im[b] * wr;
        re[b] = re[a] - tr;
        im[b] = im[a] - ti;
        re[a] += tr;
        im[a] += ti;
      }
    }
  }
  const q = new Float64Array(512);
  let sum = 0;
  for (let k = 0; k < 512; k++) sum += q[k] = re[k] * re[k] + im[k] * im[k];
  for (let k = 0; k < 512; k++) q[k] /= sum;
  let nearest = 0, distance = Infinity;
  for (let j = 0; j < 500; j++) {
    const r = refs[j];
    let d = 0;
    for (let k = 0; k < 512; k++) {
      const e = q[k] - r[k];
      d += e * e;
    }
    if (d < distance) {
      distance = d;
      nearest = j;
    }
  }
  return { rms: Math.sqrt(m2 / n), kurtosis: (n * m4) / (m2 * m2), nearest, distance };
}
