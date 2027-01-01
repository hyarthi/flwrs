-- One axis, as analysis.js. A script keeps nothing between events but its
-- state, so the signatures are worked out on the fly.
local s, n = payload.samples, 1024
local re, im = {}, {}
local mean, m2, m4 = 0, 0, 0
for i = 1, n do mean = mean + s[i] end
mean = mean / n
for i = 0, n - 1 do
  local d = s[i + 1] - mean
  m2 = m2 + d * d
  m4 = m4 + d * d * d * d
  local r = 0
  for b = 0, 9 do r = r | ((i >> b) & 1) << (9 - b) end
  re[r + 1] = d * (0.5 - 0.5 * math.cos(2 * math.pi * i / n))
  im[i + 1] = 0.0
end
local size = 2
while size <= n do
  local half = size // 2
  for j = 0, half - 1 do
    local wr, wi = math.cos(-2 * math.pi * j / size), math.sin(-2 * math.pi * j / size)
    for a = j + 1, n, size do
      local b = a + half
      local tr, ti = re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr
      re[b], im[b] = re[a] - tr, im[a] - ti
      re[a], im[a] = re[a] + tr, im[a] + ti
    end
  end
  size = size * 2
end
local q, sum = {}, 0
for k = 1, 512 do
  q[k] = re[k] * re[k] + im[k] * im[k]
  sum = sum + q[k]
end
for k = 1, 512 do q[k] = q[k] / sum end
local nearest, distance = 0, math.huge
local exp, r = math.exp, {}
for j = 0, 499 do
  local centre, width, total, d = (j * 37) % 512, 4 + j % 13, 0, 0
  for k = 1, 512 do
    local z = (k - 1 - centre) / width
    r[k] = exp(-z * z)
    total = total + r[k]
  end
  for k = 1, 512 do
    local e = q[k] - r[k] / total
    d = d + e * e
  end
  if d < distance then nearest, distance = j, d end
end
return { device = payload.device, t = payload.t, v = payload.v, rms = math.sqrt(m2 / n),
  kurtosis = n * m4 / (m2 * m2), nearest = nearest, distance = distance }
