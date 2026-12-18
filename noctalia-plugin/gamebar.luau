--!nonstrict
-- valw gamebar bar widget: a glyph coloured by the daemon's state, fed by
-- `valw gamebar --watch`. Left click toggles the panel, right click saves
-- the replay.

-- valw prints "error: <message>" first on a failure.
local function errorMessage(lines)
  for _, line in ipairs(lines) do
    local message = string.match(line, "^error: (.+)$")
    if message then
      return message
    end
  end
  return noctalia.tr("error.failed")
end

-- A quick command as a stream (runAsync with a callback kills after 5 s);
-- stderr joins the stream and the exit status comes last.
local function capture(command)
  local lines = {}
  local started = noctalia.runStream("(" .. command .. ") 2>&1; echo valw-exit:$?", function(line)
    local code = string.match(line, "^valw%-exit:(%d+)$")
    if code == nil then
      table.insert(lines, line)
    elseif code ~= "0" then
      noctalia.notifyError("valw", errorMessage(lines))
    end
  end)
  if not started then
    noctalia.notifyError("valw", noctalia.tr("error.failed"))
  end
end

-- `valw gamebar --watch` as one stream. Noctalia has no timer API, so the
-- shell restarts it 5 s after it ends (daemon gone) and says so first. The
-- children run in the background and the trap kills them, so stopping or
-- reloading the stream never leaves a watcher behind.
local WATCH = "trap 'kill $p 2>/dev/null; exit' TERM INT HUP; "
  .. "while :; do valw gamebar --watch 2>&1 & p=$!; wait $p; echo valw-offline; sleep 5 & p=$!; wait $p; done"

-- The status of a stream line: a table, false for "daemon gone", nil for
-- anything else (valw's own error text while it is down).
local function parseLine(line)
  if line == "valw-offline" then
    return false
  end
  if string.sub(line, 1, 1) ~= "{" then
    return nil
  end
  local status = noctalia.json.decode(line)
  if type(status) == "table" then
    return status
  end
  return nil
end

-- The theme's `#rrggbb` from the status, else a palette role.
local function accent(status, key, role)
  local accents = status.accents
  if type(accents) == "table" then
    local hex = accents[key]
    if type(hex) == "string" and string.match(hex, "^#%x%x%x%x%x%x$") then
      return hex
    end
  end
  return role
end

local function show(glyph, color, tooltip)
  barWidget.setGlyph(glyph)
  barWidget.setGlyphColor(color)
  barWidget.setColor(color)
  barWidget.setTooltip(tooltip)
end

-- The error text, if the status has one. A JSON null may decode to a
-- sentinel rather than nil, so only a non-empty string counts.
local function errorOf(status)
  local e = status.error
  if type(e) == "string" and e ~= "" then
    return e
  end
  return nil
end

local function onStatus(status)
  if status == false then
    show("video-off", "on_surface_variant", noctalia.tr("gamebar.offline"))
  elseif status.recording then
    show("video", accent(status, "rec", "error"), noctalia.tr("gamebar.tooltip"))
  elseif errorOf(status) ~= nil then
    show("alert-triangle", "error", errorOf(status))
  elseif status.replay then
    show("repeat", accent(status, "replay", "secondary"), noctalia.tr("gamebar.tooltip"))
  else
    show("video", "on_surface", noctalia.tr("gamebar.tooltip"))
  end
end

show("video-off", "on_surface_variant", noctalia.tr("gamebar.offline"))
if not noctalia.runStream(WATCH, function(line)
  local status = parseLine(line)
  if status ~= nil then
    onStatus(status)
  end
end) then
  noctalia.notifyError("valw", noctalia.tr("error.failed"))
end

function onClick()
  capture("valw gamebar toggle")
end

function onRightClick()
  capture("valw gamebar save")
end
