--!nonstrict
-- The replay tile. Runs after stubs.luau and replay_tile.luau.

local WATCH = "while :; do valw gamebar --watch 2>&1"
assert(#calls.stream == 1 and string.sub(calls.stream[1], 1, #WATCH) == WATCH, "one watch stream")
assert(shown.label == "replay.label", "label")
assert(shown.active == false, "inactive until told")

emit("while :;", statusLine({ replay = true }))
assert(shown.active == true, "replay on")
emit("while :;", statusLine({ replay = false }))
assert(shown.active == false, "replay off")
emit("while :;", statusLine({ replay = true }))
emit("while :;", "valw-offline")
assert(shown.active == false, "offline is inactive")
ok("active follows the stream")

reset()
onClick()
assert(calls.stream[1] == "(valw gamebar replay toggle) 2>&1; echo valw-exit:$?", calls.stream[1])
reset()
fake.streams["(valw gamebar replay toggle"] = valwFailure("valw gamebar is not running", 1)
onClick()
assert(calls.notify[1][2] == "valw gamebar is not running", "failure notified")
ok("click")
