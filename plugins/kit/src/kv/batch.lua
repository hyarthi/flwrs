-- A kv batch, atomically (a Redis script runs alone). KEYS[1]: the applied
-- key; KEYS[1 + i]: step i's key. ARGV[1]: the applied window in ms (0: no
-- idempotency), ARGV[2]: the number of steps, then 4 arguments per step:
--   get    required ('1' / '0')
--   set    value, ttl ms ('' none), when ('always' / 'nx' / 'xx')
--   del    -
--   exists -
--   incr   by, ttl ms on creation ('' none), kind ('i' / 'f')
-- Returns one {tag, data} pair per step: v value, n missing, b '1' / '0',
-- x number, s stopped (why; the last). Commands are pcall'ed: a failure
-- stops the batch like a missing required key, and the results are kept.
local window = tonumber(ARGV[1])
if window > 0 then
  local done = redis.call('GET', KEYS[1])
  if done then
    return cmsgpack.unpack(done)
  end
end
local out = {}
local a = 3
local function failed(r)
  return type(r) == 'table' and r.err
end
for i = 1, tonumber(ARGV[2]) do
  local key = KEYS[i + 1]
  local op, x, y, z = ARGV[a], ARGV[a + 1], ARGV[a + 2], ARGV[a + 3]
  a = a + 4
  local r
  if op == 'get' then
    r = redis.pcall('GET', key)
    if failed(r) then
      out[i] = {'s', key .. ': ' .. r.err}
    elseif r then
      out[i] = {'v', r}
    elseif x == '1' then
      out[i] = {'s', key .. ': missing'}
    else
      out[i] = {'n', ''}
    end
  elseif op == 'set' then
    local args = {'SET', key, x}
    if y ~= '' then
      args[#args + 1] = 'PX'
      args[#args + 1] = y
    end
    if z == 'nx' then
      args[#args + 1] = 'NX'
    elseif z == 'xx' then
      args[#args + 1] = 'XX'
    end
    r = redis.pcall(unpack(args))
    if failed(r) then
      out[i] = {'s', key .. ': ' .. r.err}
    else
      out[i] = {'b', r and '1' or '0'}
    end
  elseif op == 'del' or op == 'exists' then
    r = redis.pcall(op == 'del' and 'DEL' or 'EXISTS', key)
    if failed(r) then
      out[i] = {'s', key .. ': ' .. r.err}
    else
      out[i] = {'b', tostring(r)}
    end
  elseif op == 'incr' then
    local current = redis.pcall('GET', key)
    local ok
    if failed(current) then
      out[i] = {'s', key .. ': ' .. current.err}
    elseif current and z == 'i' and not string.match(current, '^%s*[-+]?%d+%s*$') then
      out[i] = {'s', key .. ': not an integer'}
    elseif current and z == 'f' and not tonumber(current) then
      out[i] = {'s', key .. ': not a number'}
    else
      r = redis.pcall(z == 'f' and 'INCRBYFLOAT' or 'INCRBY', key, x)
      if failed(r) then
        local why = r.err
        if string.find(why, 'overflow') then
          why = 'the number would overflow'
        end
        out[i] = {'s', key .. ': ' .. why}
      else
        if not current and y ~= '' then
          redis.call('PEXPIRE', key, y)
        end
        out[i] = {'x', tostring(r)}
      end
    end
  end
  if out[i][1] == 's' then
    break
  end
end
if window > 0 then
  redis.call('SET', KEYS[1], cmsgpack.pack(out), 'PX', window)
end
return out
