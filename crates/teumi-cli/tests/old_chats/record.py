"""Records a chat as a release writes it, for tests/old_chats.rs.

    python3 record.py <the release's teumi>

The chat goes into a folder named after the version: files made and changed, a
command that ends and one that is stopped, a change taken back, a restart, a
summary (since 0.1.21), and at the end the program is killed in the middle of a
command. The model is a stand-in
in this process: it costs nothing and nothing leaves the machine.
"""
import glob, json, os, re, shutil, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TEUMI = os.path.abspath(sys.argv[1])
VERSION = subprocess.check_output([TEUMI, "--version"], text=True).split()[-1]
# The releases before refuse a context as small as the one below.
SUMS_UP = [int(n) for n in VERSION.split(".")] >= [0, 1, 21]


def call(tool, **args):
    return (tool, args)


# What the model does about the newest message that has the words.
MODEL = {
    "make notes": [
        ("I write the notes.", [call("write", path="notes.txt", content="one\ntwo\nthree\n")]),
        ("The notes are there, with three lines.", []),
    ],
    "change two": [
        ("I look first.", [call("read", path="notes.txt")]),
        ("Now the change.", [call("edit", path="notes.txt", old_string="two", new_string="2")]),
        ("Line two is a figure now.", []),
    ],
    "count the lines": [
        ("", [call("bash", command="wc -l < notes.txt; ls")]),
        ("Three lines, and one file.", []),
    ],
    "wait a minute": [("", [call("bash", command="sleep 61")]), ("Waited.", [])],
    "what is in": [
        ("", [call("bash", command="cat notes.txt"), call("bash", command="cat absent.txt")]),
        ("One, 2, three. The other file is not there." + " There is more to say." * 700 * SUMS_UP, []),
    ],
    "drop three": [
        ("Gone it is.", [call("edit", path="notes.txt", old_string="three\n", new_string="")]),
        ("Line three is gone.", []),
    ],
    "and then": [("Then we are done.", [])],
    "build it": [
        ("I start the build.", [call("bash", command="echo started; sleep 62")]),
        ("Built.", []),
    ],
}
SUMMARY = "The user has notes.txt with three lines and made two a figure."


def next_turn(body):
    messages = body["messages"] if body.get("tools") else []
    for at in range(len(messages) - 1, -1, -1):
        if messages[at]["role"] != "user":
            continue
        for words, turns in MODEL.items():
            if words in json.dumps(messages[at]["content"]):
                done = sum(m["role"] == "assistant" for m in messages[at + 1 :])
                return len(messages), turns[min(done, len(turns) - 1)]
    return 0, (SUMMARY, [])


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        size, (text, calls) = next_turn(body)
        calls = [
            {"index": i, "id": f"c{size}_{i}", "type": "function",
             "function": {"name": name, "arguments": json.dumps(args)}}
            for i, (name, args) in enumerate(calls)
        ]
        end = "tool_calls" if calls else "stop"
        said = {"role": "assistant", "content": text, **({"tool_calls": calls} if calls else {})}
        usage = {"prompt_tokens": len(json.dumps(body)) // 4, "completion_tokens": 50}
        if body.get("stream"):
            kind = "text/event-stream"
            events = [
                {"choices": [{"index": 0, "delta": said}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": end}]},
                {"choices": [], "usage": usage},
            ]
            out = "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"
        else:
            kind = "application/json"
            out = json.dumps({"choices": [{"message": said, "finish_reason": end}], "usage": usage})
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out.encode())


class Editor:
    """An ACP client: the way to talk to it that every release has."""

    def __init__(self):
        self.process = start("acp", "--provider", "openai-compat", "--model", "stand-in", "--approve-all")
        self.answers, self.id = {}, 0
        threading.Thread(target=self.listen, daemon=True).start()
        self.wait(self.ask("initialize", protocolVersion=1, clientCapabilities={}))
        new = self.wait(self.ask("session/new", cwd=project, mcpServers=[]))
        self.session = new["result"]["sessionId"]

    def listen(self):
        for line in self.process.stdout:
            message = json.loads(line)
            if "method" not in message:
                self.answers[message["id"]] = message

    def tell(self, **message):
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()

    def ask(self, method, **params):
        self.id += 1
        self.tell(id=self.id, method=method, params=params)
        return self.id

    def say(self, text):
        return self.ask("session/prompt", sessionId=self.session, prompt=[{"type": "text", "text": text}])

    def wait(self, id):
        until = time.time() + 60
        while id not in self.answers:
            assert time.time() < until, "no answer"
            time.sleep(0.05)
        assert "error" not in self.answers[id], self.answers[id]
        return self.answers[id]


def start(*args):
    return subprocess.Popen([TEUMI, *args], cwd=project, env=env, text=True, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)


def kill_in_a_command(process):
    time.sleep(4)
    process.kill()
    process.wait()


model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=model.serve_forever, daemon=True).start()
work = os.path.realpath(tempfile.mkdtemp())
home, project = work + "/home", work + "/project"
os.makedirs(home)
subprocess.run(["git", "init", "-q", project], check=True)
env = {
    "PATH": os.environ["PATH"], "HOME": home, "OPENAI_API_KEY": "made-up", "NO_PROXY": "127.0.0.1",
    "OPENAI_BASE_URL": f"http://127.0.0.1:{model.server_port}/v1",
}

editor = Editor()
editor.wait(editor.say("Please make notes with three lines"))
editor.wait(editor.say("Now change two to a figure"))
editor.wait(editor.say("Please count the lines"))
stopped = editor.say("Please wait a minute")
time.sleep(3)
editor.tell(method="session/cancel", params={"sessionId": editor.session})
editor.wait(stopped)
editor.wait(editor.say("Never mind. Tell me what is in notes.txt and absent.txt"))
editor.wait(editor.say("Then drop three, please"))
editor.process.kill()
editor.process.wait()
assert start("rewind").wait() == 0

log = glob.glob(home + "/.*/sessions/*.jsonl")[0]
again = ["--provider", "openai-compat", "--model", "stand-in", "--approve-all", "--resume=" + os.path.basename(log)[:-6]]
full = ["--max-input-tokens", "9000", "--compact-threshold", "0.5"] * SUMS_UP
job = start(*again, *full, "Good, and then? It costs 5 \u20ac")
job.communicate()
assert job.returncode == 0
kill_in_a_command(start(*again, "Please build it"))

to = os.path.join(os.path.dirname(os.path.abspath(__file__)), "v" + VERSION)
shutil.rmtree(to, ignore_errors=True)
os.mkdir(to)
for file in glob.glob(log[:-5] + "[jmr]*"):
    with open(file) as f:
        text = f.read().replace(work, "/WORK")
    with open(os.path.join(to, re.sub(r"^[^.]*", "chat", os.path.basename(file))), "w") as f:
        f.write(text)
shutil.rmtree(work)
kinds = [json.loads(line)["type"] for line in open(to + "/chat.jsonl")]
print(VERSION, {kind: kinds.count(kind) for kind in dict.fromkeys(kinds)})
