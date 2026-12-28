# Runs one run_workflow script. The host talks to it in JSON lines: the first line on stdin is the
# job, later ones answer requests by id; requests and notices go out on stdout.
import ast, asyncio, contextvars, inspect, itertools, json, linecache, os, sys, threading, traceback
import weakref

sys.dont_write_bytecode = True
_inbox = os.fdopen(os.dup(0), "r", encoding="utf-8")
_outbox = os.fdopen(os.dup(1), "w", encoding="utf-8")
_devnull = os.open(os.devnull, os.O_RDONLY)
os.dup2(_devnull, 0)
os.close(_devnull)
os.dup2(2, 1)  # whatever the script or its children print goes to stderr, never into the protocol
sys.stdin = open(os.devnull)
sys.stdout = sys.stderr
_FILE = "<workflow>"
_write_lock = threading.Lock()


class WorkflowError(Exception):
    pass


class BudgetExceeded(WorkflowError):
    """A with_budget limit was reached."""


def _post(op, **fields):
    fields["op"] = op
    line = json.dumps(fields)
    with _write_lock:
        _outbox.write(line + "\n")
        _outbox.flush()


class _Host:
    """Requests waiting for the host's answer."""

    def __init__(self):
        self.loop = None
        self.waiting = {}
        self.ids = itertools.count(1)
        self.over = False

    def listen(self):
        for line in _inbox:
            answer = json.loads(line)
            try:
                self.loop.call_soon_threadsafe(self.settle, answer)
            except RuntimeError:
                break
        os._exit(0 if self.over else 1)

    def settle(self, answer):
        future = self.waiting.pop(answer.get("id"), None)
        if future is not None and not future.done():
            future.set_result(answer)

    async def ask(self, op, **fields):
        number = next(self.ids)
        future = self.waiting[number] = asyncio.get_running_loop().create_future()
        _post(op, id=number, **fields)
        try:
            return await future
        except asyncio.CancelledError:
            if self.waiting.pop(number, None) is not None:
                _post("cancel", id=number)
            raise


_host = _Host()
_KEYS = ("input_tokens", "output_tokens", "cache_read_tokens", "total_tokens")


class _Usage(dict):
    def __init__(self):
        super().__init__((key, 0) for key in _KEYS)

    def add(self, other):
        for key in _KEYS:
            self[key] += int(other.get(key, 0))


_total = _Usage()
_scopes = contextvars.ContextVar("budget_scopes", default=())
_promises = []
_defined = []
_dropped = []


def _breach(scopes):
    """Unwinds to the outermost enclosing limit that was reached, past any `except Exception`."""
    inside = _scopes.get()
    for scope in scopes:
        if scope._breach is None:
            continue
        running = scope._task is not None and not scope._task.done()
        if running and scope in inside:
            if scope._task is not asyncio.current_task():
                scope._task.cancel()
            raise asyncio.CancelledError()
        raise scope._breach


def _count_agent(handle, scopes):
    for scope in scopes:
        if handle._number in scope._agents:
            continue
        if scope.max_agents is not None and len(scope._agents) >= scope.max_agents:
            scope._breach = scope._breach or BudgetExceeded(
                "budget of %d agent(s) spent" % scope.max_agents
            )
    _breach(scopes)
    for scope in scopes:
        scope._agents.add(handle._number)


def _count_tokens(usage, handle):
    scopes = _scopes.get()
    for counter in [_total] + [scope._tokens for scope in scopes]:
        counter.add(usage)
    if handle is not None:
        handle._tokens.add(usage)
    for scope in scopes:
        if scope.max_tokens is not None and scope._tokens["total_tokens"] > scope.max_tokens:
            scope._breach = scope._breach or BudgetExceeded(
                "budget of %d token(s) spent" % scope.max_tokens
            )
    _breach(scopes)


def _short(text):
    first = text.strip().splitlines()[0]
    return first if len(first) <= 40 else first[:40] + "..."


def _prompt_text(prompt):
    if isinstance(prompt, str) and prompt.strip():
        return prompt
    raise ValueError("agent: prompt must be a non-empty string")


def _schema_text(schema):
    if schema is None or schema == "":
        raise ValueError("agent: schema is required")
    return schema if isinstance(schema, str) else json.dumps(schema)


async def _run_on_host(op, handle, **fields):
    answer = await _host.ask(op, **fields)
    owner = handle()
    if owner is not None and answer.get("conversation_id"):
        owner._conversation = answer["conversation_id"]
    if answer.get("error"):
        raise WorkflowError(answer["error"])
    _count_tokens(answer.get("tokens") or {}, owner)
    return answer.get("result")


class _Promise:
    """Work that starts at the first await and runs once."""

    _future = None

    def __await__(self):
        if self._future is None:
            self._future = asyncio.ensure_future(self._work())
        return self._future.__await__()


class _Agent:
    _numbers = itertools.count(1)
    _use = None  # "once" when awaited, "turns" when called
    _future = None

    def __init__(self, prompt, schema, role, type_name, workspace, model):
        self._prompt = None  # __del__ may see a half-built agent
        for name, value in (("role", role), ("model", model)):
            if value is not None and not isinstance(value, str):
                raise ValueError("agent: %s must be a string" % name)
        if not isinstance(type_name, str) or not type_name:
            raise ValueError("agent: type_name must be a non-empty string")
        if workspace not in ("inherit", "branch", "share"):
            raise ValueError(
                "agent: workspace must be 'inherit', 'branch', or 'share', got %r" % (workspace,)
            )
        self._schema = None if schema is None else _schema_text(schema)
        self._role = role or ""
        self._where = {"type_name": type_name, "workspace": workspace, "model": model}
        self._number = next(self._numbers)
        self._tokens = _Usage()
        self._conversation = None
        _count_agent(self, _scopes.get())
        self._prompt = None if prompt is None else _prompt_text(prompt)
        _defined.append(weakref.ref(self))

    @property
    def conversation_id(self):
        return self._conversation

    def __repr__(self):
        if self._prompt is not None:
            return "agent(%r)" % _short(self._prompt)
        return "agent(role=%r)" % self._role if self._role else "agent()"

    def _spec(self, **more):
        return dict(self._where, prompt=self._prompt or "", role=self._role, **more)

    def __await__(self):
        if self._use == "turns":
            raise TypeError(
                "%s was called for turns, so it cannot be awaited as a single-use agent; await its"
                " calls instead" % self
            )
        if self._prompt is None:
            raise TypeError(
                "%s has no prompt to run; call it for a turn: await a(prompt, schema)" % self
            )
        spec = self._spec(schema=_schema_text(self._schema))
        self._use = "once"
        if self._future is None:
            _count_agent(self, _scopes.get())
            self._future = asyncio.ensure_future(
                _run_on_host("agent", weakref.ref(self), agent=self._number, spec=spec)
            )
        return self._future.__await__()

    def __call__(self, prompt, schema=None):
        if self._use == "once":
            raise TypeError(
                "%s was awaited, which ran it once and ended it; it cannot be called for turns"
                % self
            )
        turn = _Turn(self, _prompt_text(prompt), _schema_text(schema or self._schema))
        if self._use is None:
            _count_agent(self, _scopes.get())
            self._use = "turns"
            _post("start", agent=self._number, spec=self._spec())
        return turn

    def __del__(self):
        try:
            if self._use == "turns":
                _host.loop.call_soon_threadsafe(_end_agent, self._number)
            elif self._use is None and self._prompt is not None:
                _dropped.append(repr(self))
        except Exception:
            pass  # the interpreter or the loop is gone, and the host ends every agent itself


def _end_agent(number):
    _post("kill", agent=number)


class _Turn(_Promise):
    def __init__(self, owner, prompt, schema):
        self._agent = weakref.ref(owner)
        self._number = owner._number
        self._label = "%r(%r)" % (owner, _short(prompt))
        self._spec = {"prompt": prompt, "schema": schema}
        _promises.append(self)

    def __repr__(self):
        return self._label

    async def _work(self):
        owner = self._agent()
        if owner is None:
            raise WorkflowError("%s was deleted" % self._label)
        _count_agent(owner, _scopes.get())
        del owner
        return await _run_on_host("turn", self._agent, agent=self._number, spec=self._spec)


def _discard(value):
    """Marks work that will not run as dealt with."""
    if inspect.iscoroutine(value):
        value.close()
    elif isinstance(value, _Agent):
        value._use = value._use or "once"
    elif isinstance(value, _Promise) and value._future is None:
        value._future = False


def _checked(caller, value):
    if inspect.isawaitable(value):
        return value
    raise TypeError(
        "%s: fn must return an awaitable such as agent(...), got %s"
        % (caller, type(value).__name__)
    )


class _Parallel(_Promise):
    def __init__(self, items, fn):
        self._items, self._fn = items, fn

    async def _work(self):
        values, running = [], []
        try:
            for item in self._items:
                values.append(_checked("parallel", self._fn(item)))
                running.append(asyncio.ensure_future(values[-1]))
            return list(await asyncio.gather(*running))
        except BaseException:
            for value in values:
                if not inspect.iscoroutine(value):
                    _discard(value)
            for task in running:
                task.cancel()
            raise


class _Pipeline(_Promise):
    def __init__(self, items, fn):
        self._items, self._fn = items, fn

    async def _work(self):
        return [await _checked("pipeline", self._fn(item)) for item in self._items]


class _Scope:
    def __init__(self, max_tokens, max_agents):
        self.max_tokens, self.max_agents = max_tokens, max_agents
        self._agents = set()
        self._tokens = _Usage()
        self._breach = None
        self._task = None

    @property
    def created(self):
        return len(self._agents)

    def agent(self, *args, **kwargs):
        handle = agent(*args, **kwargs)
        try:
            _count_agent(handle, (self,))
        except BaseException:
            _discard(handle)
            raise
        return handle


def agent(prompt=None, schema=None, role=None, type_name="self", workspace="inherit", model=None):
    """An agent: `await` it for one run, or call it for turns in one conversation."""
    return _Agent(prompt, schema, role, type_name, workspace, model)


def parallel(items, fn):
    """Awaits fn(item) for all items at once; results in item order."""
    return _Parallel(items, fn)


def pipeline(items, fn):
    """Awaits fn(item) for one item after the other."""
    return _Pipeline(items, fn)


def log(*args):
    if not args:
        raise TypeError("log: requires at least 1 argument")
    _post("log", message=" ".join(map(str, args)))


def phase(name):
    _post("phase", name=str(name))
    return name


def tokens_used(agent_or_scope=None):
    """Token counts of the workflow, one agent, or one budget scope."""
    if agent_or_scope is None:
        return dict(_total)
    if isinstance(agent_or_scope, (_Agent, _Scope)):
        return dict(agent_or_scope._tokens)
    raise TypeError(
        "tokens_used: expected an agent, budget scope, or None, got %s"
        % type(agent_or_scope).__name__
    )


def _takes_scope(fn):
    try:
        parameters = inspect.signature(fn).parameters.values()
    except (TypeError, ValueError):
        return False
    return any(p.kind in (p.POSITIONAL_ONLY, p.POSITIONAL_OR_KEYWORD) for p in parameters)


async def with_budget(
    awaitable, max_tokens=None, max_agents=None, max_seconds=None, *, timeout=None
):
    """Awaits work that may spend at most the given tokens, agents and seconds."""

    def refuse(problem):
        _discard(awaitable)
        raise ValueError("with_budget: " + problem)

    for name, value in (("max_tokens", max_tokens), ("max_agents", max_agents)):
        if value is not None and (type(value) is not int or value < 1):
            refuse("%s must be a positive integer" % name)
    if max_seconds is not None and timeout is not None:
        refuse("set at most one of max_seconds and timeout")
    seconds = timeout if max_seconds is None else max_seconds
    if seconds is not None and (type(seconds) not in (int, float) or not 0 < seconds < 1e9):
        refuse("max_seconds must be a positive number")
    scope = _Scope(max_tokens, max_agents)

    async def body():
        work = awaitable
        if callable(work) and not inspect.isawaitable(work):
            work = work(scope) if _takes_scope(work) else work()
        return await _checked("with_budget", work)

    token = _scopes.set(_scopes.get() + (scope,))
    try:
        scope._task = asyncio.ensure_future(body())
    finally:
        _scopes.reset(token)
    try:
        done, _ = await asyncio.wait({scope._task}, timeout=seconds)
    except asyncio.CancelledError:
        scope._task.cancel()
        raise
    if not done:
        scope._breach = scope._breach or BudgetExceeded("budget of %g second(s) spent" % seconds)
        scope._task.cancel()
        await asyncio.wait({scope._task})
    if scope._breach is not None:
        if not scope._task.cancelled():
            scope._task.exception()
        raise scope._breach
    return scope._task.result()


class Step(dict):
    """One conversation step; missing fields read as None."""

    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)
        return self.get(name)


def _names(field, value):
    if value is None:
        return None
    if isinstance(value, str):
        return {value}
    names = set(value)
    if all(isinstance(name, str) for name in names):
        return names
    raise ValueError("trajectory: %s must be a list of strings" % field)


async def trajectory(last=None, types=None, tools=None, min_index=None, max_index=None):
    """The conversation's steps before this workflow, oldest first."""
    if last is not None and (type(last) is not int or last < 1):
        raise ValueError("trajectory: last must be a positive integer")
    for name, value in (("min_index", min_index), ("max_index", max_index)):
        if value is not None and (type(value) is not int or value < 0):
            raise ValueError("trajectory: %s must be a non-negative integer" % name)
    types, tools = _names("types", types), _names("tools", tools)
    answer = await _host.ask("trajectory")
    steps = [
        Step(step)
        for step in answer["result"]
        if (types is None or step["type"] in types)
        and (tools is None or step.get("tool") in tools)
        and (min_index is None or step["index"] >= min_index)
        and (max_index is None or step["index"] <= max_index)
    ]
    return steps if last is None else steps[-last:]


def _failure(error):
    """The error with the script line it came from and the script's part of the traceback."""
    if isinstance(error, SyntaxError) and error.filename == _FILE:
        return "workflow execution failed (line %s): SyntaxError: %s" % (error.lineno, error.msg)
    frames = [f for f in traceback.extract_tb(error.__traceback__) if f.filename != __file__]
    own = [f for f in frames if f.filename == _FILE]
    where = " (line %d)" % own[-1].lineno if own else ""
    text = "workflow execution failed%s: %s" % (
        where,
        "".join(traceback.format_exception_only(type(error), error)).strip(),
    )
    if own:
        text += "\nTraceback (most recent call last):\n" + "".join(traceback.format_list(frames))
    return text.rstrip()


async def _execute(job):
    script = ast.parse(job["source"], _FILE)
    shown = script.body[-1] if script.body and isinstance(script.body[-1], ast.Expr) else None
    if shown is not None:
        script.body[-1] = ast.copy_location(
            ast.Assign([ast.Name("__shown__", ast.Store())], shown.value), shown
        )
        ast.fix_missing_locations(script)
    code = compile(script, _FILE, "exec", ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
    scope = {
        "__name__": "__main__",
        "args": job["args"],
        "CONVERSATION_ID": job["conversation_id"],
        "STEP_INDEX": job["step_index"],
        "WORKSPACES": tuple(job["workspaces"]),
    }
    for primitive in (
        log, phase, agent, parallel, pipeline, tokens_used, with_budget, trajectory, BudgetExceeded
    ):
        scope[primitive.__name__] = primitive
    result = eval(code, scope)
    if inspect.iscoroutine(result):
        await result
    if scope.get("__shown__") is not None:
        print(repr(scope["__shown__"]))
    idle = [repr(p) for p in _promises if p._future is None]
    for reference in _defined:
        handle = reference()
        if handle is not None and handle._use is None and handle._prompt is not None:
            idle.append(repr(handle))
    idle += _dropped
    if idle:
        raise _Unawaited("workflow execution failed: %s was never awaited" % idle[0])


class _Unawaited(Exception):
    pass


async def _main():
    job = json.loads(_inbox.readline())
    linecache.cache[_FILE] = (
        len(job["source"]), None, job["source"].splitlines(True), _FILE
    )
    sys.argv = [_FILE]
    _host.loop = asyncio.get_running_loop()
    threading.Thread(target=_host.listen, daemon=True).start()
    error = None
    try:
        await _execute(job)
    except _Unawaited as unawaited:
        error = str(unawaited)
    except SystemExit as leaving:
        if leaving.code not in (None, 0):
            error = "workflow execution failed: SystemExit: %s" % (leaving.code,)
    except BaseException as failure:
        error = _failure(failure)
    sys.stderr.flush()
    _host.over = True
    _post("done", error=error)
    os._exit(0)


asyncio.run(_main())
