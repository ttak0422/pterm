-- Compare a managed attachment with the same repaint in Neovim's own terminal.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
local pterm = require("pterm")
local sockets = vim.fn.tempname()
vim.fn.mkdir(sockets, "p")
pterm.setup({ socket_dir = sockets, auto_redraw = false })
local function check(managed)
	vim.cmd("enew")
	local child = {
		"sh",
		"-c",
		[[stty -echo; printf 'ready'; read -r _; printf '\033[H\033[2J› ▽にほん\033[2;6r\033[2K› 日本\033[r\033[5;1Hdone'; read -r _]],
	}
	local job
	if managed then
		pterm.open("composition", vim.list_extend({ "composition" }, child))
		job = vim.api.nvim_get_option_value("channel", { buf = 0 })
	else
		job = vim.fn.jobstart(child, { term = true })
	end
	local buf = vim.api.nvim_get_current_buf()
	local function lines()
		return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
	end
	assert(
		vim.wait(5000, function()
			return vim.tbl_contains(lines(), "ready")
		end),
		"terminal startup"
	)
	vim.fn.chansend(job, "\n")
	assert(
		vim.wait(5000, function()
			return vim.tbl_contains(lines(), "done")
		end),
		"terminal repaint"
	)
	local rows = lines()
	vim.fn.jobstop(job)
	return { rows[#rows - vim.api.nvim_win_get_height(0) + 1], rows[#rows - vim.api.nvim_win_get_height(0) + 2] }
end
local ok, err = xpcall(function()
	local native = check(false)
	assert(vim.deep_equal(native, { "› 日本", "" }), vim.inspect(native))
	local managed = check(true)
	assert(vim.deep_equal(managed, native), vim.inspect(managed))
end, debug.traceback)
pcall(pterm.kill, "composition")
assert(ok, err)
print("Neovim composition repaint passed")
