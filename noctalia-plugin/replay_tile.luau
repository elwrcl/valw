--!nonstrict
-- valw gamebar control-center tile: the replay buffer on or off, following
-- `valw gamebar --watch`.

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

shortcut.setLabel(noctalia.tr("replay.label"))
shortcut.setIcon("repeat", "repeat")
shortcut.setActive(false)

if not noctalia.runStream(WATCH, function(line)
  local status = parseLine(line)
  if status == false then
    shortcut.setActive(false)
  elseif status ~= nil then
    shortcut.setActive(status.replay == true)
  end
end) then
  noctalia.notifyError("valw", noctalia.tr("error.failed"))
end

function onClick()
  capture("valw gamebar replay toggle")
end
