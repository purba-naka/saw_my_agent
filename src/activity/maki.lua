-- Records Maki tool calls with saw-my-agent. It observes only: nothing here
-- can change or fail a call, and tool output is never sent.
--
-- 1. Save this file as lua/saw_my_agent.lua in the folder for its scope:
--      @FOLDER@
-- 2. Add this line to init.lua in the same folder:
--      require("saw_my_agent")
-- 3. plugin.toml in the same folder must grant, under [permissions]:
--      run, fs_read, fs_write, session_read
-- 4. Run /reload in Maki.

-- true: every repository, without tool inputs. false: only the repository Maki
-- was started in, with inputs.
local GLOBAL = false

local home = maki.fs.root(maki.uv.cwd(), ".git")
local lock = maki.async.semaphore(1) -- one record at a time keeps their order
local logs = {} -- repository each session is being recorded in
local running = {} -- per session: calls without a result yet, by id
local instance = tostring(maki.uv.gettimeofday())
local count = 0

-- Where a session works now, or nil when it is not to be recorded.
local function place(id)
  local session = maki.session.read({ session = id })
  local cwd = session and session.cwd
  local root = cwd and maki.fs.root(cwd, ".git")
  if root and (GLOBAL or root == home) then
    return { cwd = cwd, root = root }
  end
end

local function record(payload, cwd, timeout_ms)
  local dir = maki.session.data_dir({ session = payload.session_id })
  if not dir then
    return
  end
  dir = maki.fs.joinpath(dir, "saw-my-agent")
  maki.fs.mkdir(dir, { parents = true })
  payload.cwd = cwd
  count = count + 1
  -- Jobs have no stdin, so the payload travels in a short-lived file.
  local file = maki.fs.joinpath(dir, instance .. "-" .. count .. ".json")
  if not maki.fs.write(file, maki.json.encode(payload)) then
    return
  end
  local command = { "saw-my-agent", "hook", "--maki", "--payload-file", file }
  if GLOBAL then
    table.insert(command, "--global")
  end
  local job, err = maki.fn.jobstart(command, { cwd = cwd, stdout = false, stderr = false })
  if job then
    maki.fn.jobwait(job, timeout_ms)
  else
    maki.log.warn("saw-my-agent did not start: " .. tostring(err))
  end
  maki.fs.rm(file, { force = true })
end

local function locked(fn)
  local permit = lock:acquire()
  local ok, err = pcall(fn)
  permit:release()
  if not ok then
    maki.log.warn("saw-my-agent: " .. tostring(err))
  end
end

-- Maki allows about two seconds while it shuts down.
local function finish(id)
  if logs[id] then
    record({ hook_event_name = "SessionEnd", session_id = id }, logs[id], 1500)
    logs[id] = nil
  end
end

local function send(name, data, at)
  if not at then
    return
  end
  local id = data.session_id
  locked(function()
    if logs[id] ~= at.root then
      finish(id) -- /cd moved the session to another repository
      -- Left over from a Maki that was killed while recording.
      local dir = maki.session.data_dir({ session = id })
      if dir then
        maki.fs.rm(maki.fs.joinpath(dir, "saw-my-agent"), { recursive = true, force = true })
      end
      record({ hook_event_name = "SessionStart", session_id = id }, at.cwd, 5000)
      logs[id] = at.root
    end
    record({
      hook_event_name = name,
      session_id = id,
      tool_name = data.tool,
      tool_use_id = data.tool_id,
      tool_input = not GLOBAL and data.input or nil,
      duration_ms = data.duration_ms,
      is_interrupt = data.interrupted,
    }, at.cwd, 5000)
  end)
end

maki.api.create_autocmd("ToolStart", {
  callback = function(ev)
    local data = ev.data
    data.at = place(data.session_id)
    running[data.session_id] = running[data.session_id] or {}
    running[data.session_id][data.tool_id] = data
    send("PreToolUse", data, data.at)
  end,
})

maki.api.create_autocmd("ToolDone", {
  callback = function(ev)
    local data = ev.data
    local calls = running[data.session_id] or {}
    local start = calls[data.tool_id]
    calls[data.tool_id] = nil
    -- Without a duration the call never ran.
    data.interrupted = data.is_error and not data.duration_ms
    local name = data.is_error and "PostToolUseFailure" or "PostToolUse"
    -- The result belongs where the call started, even after /cd.
    send(name, data, start and start.at or place(data.session_id))
  end,
})

-- A call stopped with Esc gets no ToolDone and would look like it still runs.
-- An idle session runs nothing, so whatever is left was interrupted.
maki.api.create_autocmd("SessionStatusChanged", {
  callback = function(ev)
    if ev.data.status ~= "idle" then
      return
    end
    local calls = running[ev.data.session_id] or {}
    running[ev.data.session_id] = nil
    for _, data in pairs(calls) do
      data.interrupted = true
      send("PostToolUseFailure", data, data.at)
    end
  end,
})

maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    local id = ev.data.session_id
    running[id] = nil
    -- After a reload the session goes on: only let queued records finish.
    locked(function()
      if ev.data.reason ~= "reload" then
        finish(id)
      end
    end)
  end,
})
