-- Start a real CLI session with no viewer, then take it over in Neovim.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
local pterm = require("pterm")
local sockets = assert(vim.uv.fs_mkdtemp("/tmp/pterm-handoff-XXXXXX"))
local name = "ai/handoff/web"
local attach = "Pterm attach " .. name
pterm.setup({ socket_dir = sockets, auto_redraw = false })

local ok, err = xpcall(function()
	local program = [[printf 'READY\n'; IFS= read -r line; printf 'reply=%s\n' "$line"; read -r done]]
	local launch = vim.system({ "pterm", "new", name, "--", "sh", "-c", program }, {
		env = { PTERM_SOCKET_DIR = sockets },
		text = true,
	}):wait()
	assert(launch.code == 0, launch.stderr)
	assert(vim.json.decode(launch.stdout).session == name, launch.stdout)
	assert(
		vim.wait(5000, function()
			return (pterm.snapshot_text(name) or ""):find("READY", 1, true)
		end, 30),
		"no output before attach"
	)

	local original = vim.api.nvim_get_current_buf()
	vim.api.nvim_buf_set_name(original, "pterm://" .. name .. "-other")
	vim.cmd(attach)
	local buf = vim.api.nvim_get_current_buf()
	assert(buf ~= original and pterm.is_connected(name), "failed to attach the running session")
	assert(vim.api.nvim_buf_is_valid(original), "attach deleted a similarly named buffer")
	local function visible(line)
		return vim.tbl_contains(vim.api.nvim_buf_get_lines(buf, 0, -1, false), line)
	end
	assert(
		vim.wait(5000, function()
			return visible("READY")
		end, 20),
		"initial screen missing"
	)
	vim.api.nvim_set_current_buf(original)
	vim.cmd(attach)
	assert(vim.api.nvim_get_current_buf() == buf, "repeat attach replaced the terminal buffer")

	local channel = vim.api.nvim_get_option_value("channel", { buf = buf })
	vim.api.nvim_set_current_buf(original)
	pterm.attach(name)
	assert(vim.api.nvim_get_current_buf() == buf, "Lua attach replaced the terminal buffer")
	assert(vim.api.nvim_get_option_value("channel", { buf = buf }) == channel, "Lua attach replaced the bridge")
	assert(vim.fn.chansend(channel, "from-neovim\r") > 0, "terminal channel closed")
	assert(
		vim.wait(5000, function()
			return visible("reply=from-neovim")
		end, 20),
		"program did not receive Neovim input"
	)
	pterm.detach(name)
	assert((pterm.snapshot_text(name) or ""):find("reply=from-neovim", 1, true), "lost session on detach")
end, debug.traceback)

if vim.tbl_contains(pterm.list(), name) then
	pterm.kill_exact(name)
end
vim.fn.delete(sockets, "rf")
assert(ok, err)
print("CLI to Neovim handoff passed")
