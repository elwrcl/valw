--!nonstrict
-- The replay tile. Runs after stubs.luau and replay_tile.luau.

local WATCH = "trap 'kill $p 2>/dev/null; exit' TERM INT HUP; while :; do valw gamebar --watch 2>&1 & p=$!; wait $p;"
assert(#calls.stream == 1 and string.sub(calls.stream[1], 1, #WATCH) == WATCH, "one watch stream")
assert(shown.label == "replay.label", "label")
assert(shown.active == false, "inactive until told")

emit("trap ", statusLine({ replay = true }))
assert(shown.active == true, "replay on")
emit("trap ", statusLine({ replay = false }))
assert(shown.active == false, "replay off")
emit("trap ", statusLine({ replay = true }))
emit("trap ", "valw-offline")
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
