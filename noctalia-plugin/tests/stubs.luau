--!nonstrict
-- Stand-ins for Noctalia's globals. Each test is run as one chunk:
-- these stubs, then the entry script, then the test (see run.sh).

calls = { run = {}, stream = {}, notify = {}, toggled = {}, closed = 0, order = {} }
fake = {
  exists = true,
  -- runAsync answers by command prefix: { exitCode, stdout, stderr }
  answers = {},
  -- runStream lines by command prefix; default: a clean exit
  streams = {},
  decoded = nil,
  -- json.decode answers by exact text (see statusLine), else `decoded`
  json = {},
}
-- runStream callbacks by command, so a test can feed lines later (emit)
handlers = {}
-- what the bar widget and the tile last showed
shown = { glyph = nil, glyphColor = nil, color = nil, tooltip = nil, label = nil, active = nil, icon = nil }
rendered = nil

local function node(kind)
  return function(props, children)
    return { kind = kind, props = props or {}, children = children or {} }
  end
end

ui = {
  row = node("row"), column = node("column"), label = node("label"),
  button = node("button"), glyph = node("glyph"), toggle = node("toggle"),
  select = node("select"), separator = node("separator"), spacer = node("spacer"),
}

noctalia = {
  tr = function(key) return key end,
  commandExists = function(_name) return fake.exists end,
  runAsync = function(command, callback)
    table.insert(calls.run, command)
    table.insert(calls.order, "run")
    if callback then
      local answer = { exitCode = 0, stdout = "", stderr = "" }
      for prefix, a in pairs(fake.answers) do
        if string.sub(command, 1, #prefix) == prefix then answer = a end
      end
      callback(answer)
    end
    return true
  end,
  -- No timeout here (runAsync with a callback kills after 5 s): captures.
  runStream = function(command, onLine)
    table.insert(calls.stream, command)
    table.insert(calls.order, "stream")
    local lines = { "valw-exit:0" }
    for prefix, l in pairs(fake.streams) do
      if string.sub(command, 1, #prefix) == prefix then lines = l end
    end
    handlers[command] = onLine
    for _, line in ipairs(lines) do onLine(line) end
    return true
  end,
  notifyError = function(title, body) table.insert(calls.notify, { title, body }) end,
  togglePanel = function(id) table.insert(calls.toggled, id) end,
  json = { decode = function(text)
    local hit = fake.json[text]
    if hit ~= nil then return hit end
    return fake.decoded
  end },
}

panel = {
  render = function(tree) rendered = tree end,
  close = function()
    calls.closed += 1
    table.insert(calls.order, "close")
  end,
}

barWidget = {
  render = function(tree) rendered = tree end,
  setTooltip = function(text) shown.tooltip = text end,
  setGlyph = function(name) shown.glyph = name end,
  setGlyphColor = function(color) shown.glyphColor = color end,
  setColor = function(color) shown.color = color end,
}

shortcut = {
  setLabel = function(text) shown.label = text end,
  setIcon = function(a, _b) shown.icon = a end,
  setActive = function(on) shown.active = on end,
}

-- Every node of `tree` that `match` accepts, depth first.
function findAll(tree, match, out)
  out = out or {}
  if type(tree) ~= "table" then return out end
  if tree.kind and match(tree) then table.insert(out, tree) end
  for _, child in ipairs(tree.children or {}) do findAll(child, match, out) end
  return out
end

function button(text)
  local found = findAll(rendered, function(n) return n.kind == "button" and n.props.text == text end)
  assert(#found == 1, "one button " .. text .. ", found " .. #found)
  return found[1]
end

-- Feeds one line to the stream started with `command` (a prefix).
function emit(prefix, line)
  for command, onLine in pairs(handlers) do
    if string.sub(command, 1, #prefix) == prefix then onLine(line) end
  end
end

-- A StatusJson line: registers what json.decode returns for it.
local statusCount = 0
function statusLine(fields)
  statusCount += 1
  local status = {
    replay = false, recording = false, error = nil,
    accents = { rec = "#cf7670", replay = "#8ca38a" },
  }
  for k, v in pairs(fields) do status[k] = v end
  local text = "{status " .. statusCount .. "}"
  fake.json[text] = status
  return text
end

function reset()
  calls = { run = {}, stream = {}, notify = {}, toggled = {}, closed = 0, order = {} }
end

-- valw's stderr on an error: the message first, then cause, hint and log.
function valwError(message)
  return "error: " .. message .. "\n  cause: something\n  log:   /home/u/.local/state/valw/logs/x.log\n"
end

-- The same as stream lines, ending with the exit status.
function valwFailure(message, code)
  return { "error: " .. message, "  log:   /home/u/.local/state/valw/logs/x.log", "valw-exit:" .. code }
end

function ok(name)
  print("ok - " .. name)
end
