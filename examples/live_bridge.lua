-- Live debugging bridge for stormworks-lua-simulator-rs.
-- Paste this into a Lua block in the game instead of your own script. Wire everything your
-- script reads into this block's composite input and use its composite output as if it were
-- your script's. In the simulator, open the Live tab and tick "Run live server" (same port).
-- Your script then runs in the simulator on live game data and its outputs come back here,
-- a few ticks late. Wire this block's video output to a monitor to see what your script draws,
-- and the monitor's composite into the input to use in-game touch.
PORT = 52700

t, seq, lag, sentAt, retryAt, waiting, fresh = 0, 0, 0, 0, 0, false, false
outN, outB = {}, ""
-- frame: draw calls to replay, have: its id, w/h: monitor size, drawnAt: last onDraw
frame, have, w, h, drawnAt = {}, "", 0, 0, -99

CALLS = {
	K = "setColor", C = "drawClear", L = "drawLine", R = "drawRect", S = "drawRectF",
	O = "drawCircle", P = "drawCircleF", T = "drawTriangle", U = "drawTriangleF",
	X = "drawText", B = "drawTextBox", M = "drawMap",
	a = "setMapColorOcean", b = "setMapColorShallows", c = "setMapColorLand",
	d = "setMapColorGrass", e = "setMapColorSand", f = "setMapColorSnow",
	g = "setMapColorRock", h = "setMapColorGravel"
}

function onTick()
	t = t + 1
	if fresh then lag, fresh = t - sentAt, false end -- ticks until new outputs are written
	if waiting and t - sentAt > 300 then waiting = false end -- reply lost, ask again
	if not waiting and t >= retryAt then
		local n, b, m = {}, "", ""
		for i = 1, 32 do
			local v = input.getNumber(i)
			n[i] = v == 0 and "" or string.gsub(string.format("%.9g", v), "e%+", "e")
			b = b .. (input.getBool(i) and "1" or "0")
		end
		if t - drawnAt < 60 then -- a monitor is being drawn: ask for the picture too
			m = string.format("&w=%.0f&h=%.0f&d=%s", w, h, have)
		end
		seq = seq + 1
		waiting, sentAt = true, t
		-- only one request in flight: the next one goes out after this reply arrives
		async.httpGet(PORT, "/sw?s=" .. seq .. "&l=" .. lag .. m
			.. "&b=" .. string.gsub(b, "0*$", "")
			.. "&n=" .. string.gsub(table.concat(n, ","), ",*$", ""))
	end
	for i = 1, 32 do
		output.setNumber(i, outN[i] or 0)
		output.setBool(i, string.sub(outB, i, i) == "1")
	end
end

function onDraw()
	w, h, drawnAt = screen.getWidth(), screen.getHeight(), t
	for _, c in ipairs(frame) do
		screen[c[1]](table.unpack(c, 2))
	end
end

function readFrame(id, cmds)
	local new = {}
	for k, args in string.gmatch(cmds, "(%a)([^|]*)") do
		local c = {CALLS[k]}
		for a in string.gmatch(args, "[^,]+") do
			-- text starts with ' and has special characters as %XX
			c[#c + 1] = tonumber(a) or string.gsub(string.sub(a, 2), "%%(%x%x)", function(x)
				return string.char(tonumber(x, 16))
			end)
		end
		if CALLS[k] then new[#new + 1] = c end
	end
	frame, have = new, id
end

function httpReply(port, request, response)
	waiting, fresh = false, true
	local s, mode, b, n, id, cmds = string.match(response, "^(%d+);(%a);([01]*);([^;]*);?(%w*);?(.*)$")
	outN, outB = {}, ""
	if not s then
		retryAt = t + 60 -- simulator not running: outputs and monitor off, try again in a second
		frame, have = {}, ""
		return
	end
	if id ~= "" then readFrame(id, cmds) end -- no id: the picture has not changed
	if mode == "L" then
		outB = b
		local i = 1
		for f in string.gmatch(n .. ",", "([^,]*),") do
			outN[i] = tonumber(f)
			i = i + 1
		end
	end
end
