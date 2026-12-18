--!nonstrict
-- The gamebar bar widget. Runs after stubs.luau and gamebar.luau.

local WATCH = "while :; do valw gamebar --watch 2>&1"

assert(#calls.stream == 1 and string.sub(calls.stream[1], 1, #WATCH) == WATCH, "one watch stream: " .. tostring(calls.stream[1]))
assert(#calls.run == 0, "never through runAsync's timeout")
assert(shown.glyph == "video-off" and shown.glyphColor == "on_surface_variant", "offline until the first line")
ok("starts the watch stream, offline first")

local function feed(fields)
  emit("while :;", statusLine(fields))
end

feed({})
assert(shown.glyph == "video" and shown.glyphColor == "on_surface", "idle")
feed({ recording = true })
assert(shown.glyph == "video" and shown.glyphColor == "#cf7670", "recording is the theme's red")
feed({ replay = true })
assert(shown.glyph == "repeat" and shown.glyphColor == "#8ca38a", "replay is the theme's green")
feed({ error = "gpu-screen-recorder is not installed" })
assert(shown.glyph == "alert-triangle" and shown.glyphColor == "error", "error")
feed({ recording = true, accents = false })
assert(shown.glyphColor == "error", "no accents: the recording role")
feed({ replay = true, accents = { rec = "red", replay = "nope" } })
assert(shown.glyphColor == "secondary", "bad accents: the replay role")
ok("glyph per state")

emit("while :;", "valw-offline")
assert(shown.glyph == "video-off" and shown.glyphColor == "on_surface_variant", "stream ended")
assert(shown.tooltip == "gamebar.offline", "offline tooltip")
emit("while :;", "error: valw gamebar is not running")
assert(shown.glyph == "video-off", "junk lines change nothing")
feed({})
assert(shown.glyph == "video" and shown.tooltip == "gamebar.tooltip", "back online")
ok("offline and back")

reset()
onClick()
assert(calls.stream[1] == "(valw gamebar toggle) 2>&1; echo valw-exit:$?", calls.stream[1])
reset()
onRightClick()
assert(calls.stream[1] == "(valw gamebar save) 2>&1; echo valw-exit:$?", calls.stream[1])
ok("clicks")

reset()
fake.streams["(valw gamebar save"] = valwFailure("no replay is running", 1)
onRightClick()
assert(calls.notify[1][1] == "valw" and calls.notify[1][2] == "no replay is running", "failure notified")
reset()
fake.streams["(valw gamebar save"] = { "valw-exit:0" }
onRightClick()
assert(#calls.notify == 0, "success is silent")
ok("right click failure")
