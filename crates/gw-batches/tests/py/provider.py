"""A fake of OpenAI's Files and Batches on a loopback port, shared by both languages.

IDs come from counters, so two providers that see the same requests give the same answers.
"""
import json
import random
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHAT, EMBED = "/v1/chat/completions", "/v1/embeddings"
BASE = 1_700_000_000
KEY = "sk-provider-key"


def line(row):
    return json.dumps(row, ensure_ascii=False).encode() + b"\n"


class Provider:
    def __init__(self, seed=0):
        self.files, self.jobs, self.calls = {}, {}, []
        self.lock = threading.RLock()
        self.rng = random.Random(seed)
        self.mangle = None  # Changes the next JSON answer. Gets and returns (status, value).
        self.count = 0
        outer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def answer(self):
                size = int(self.headers.get("content-length") or 0)
                body = self.rfile.read(size)
                if len(body) < size:
                    self.close_connection = True
                    return  # The client died while it was sending.
                assert self.headers["authorization"] == "Bearer " + KEY, self.headers
                assert self.headers["accept-encoding"] == "identity"
                with outer.lock:
                    status, data = outer.serve(self.command, self.path, self.headers, body)
                self.send_response(status)
                self.send_header("content-length", str(len(data)))
                self.send_header("content-type", "application/json")
                self.send_header("x-request-id", "private-request-id")
                self.end_headers()
                try:
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            do_GET = do_POST = do_DELETE = answer

            def log_message(self, *args):
                pass

        class Server(ThreadingHTTPServer):
            daemon_threads = True

            def handle_error(self, request, address):
                pass

        self.server = Server(("127.0.0.1", 0), Handler)
        self.address = "127.0.0.1:%d" % self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def next(self):
        self.count += 1
        return self.count

    def add_file(self, data, purpose):
        n = self.next()
        name = f"file-R{n}"
        self.files[name] = dict(id=name, object="file", purpose=purpose, bytes=len(data), created_at=BASE + n,
                                status="processed", filename="private.jsonl", data=data)
        return name

    def serve(self, method, path, headers, body):
        self.calls.append((method, path))
        status, value = self.route(method, path, headers, body)
        if isinstance(value, bytes):
            return status, value
        if self.mangle is not None:
            mangle, self.mangle = self.mangle, None
            status, value = mangle(status, value)
        return status, value if isinstance(value, bytes) else json.dumps(value).encode()

    def route(self, method, path, headers, body):
        missing = 404, {"error": {"message": "No such object " + path, "code": "missing"}}
        if (method, path) == ("POST", "/v1/files"):
            boundary = headers["content-type"].partition("boundary=")[2].encode()
            parts = body.split(b"--" + boundary)
            assert len(parts) == 4 and parts[3] == b"--\r\n", parts
            assert parts[1] == b'\r\nContent-Disposition: form-data; name="purpose"\r\n\r\nbatch\r\n'
            head, _, data = parts[2].partition(b"\r\n\r\n")
            assert head == (b'\r\nContent-Disposition: form-data; name="file"; filename="batch.jsonl"'
                            b"\r\nContent-Type: application/jsonl"), head
            return 200, self.shown(self.add_file(data[:-2], "batch"))
        if match := re.fullmatch(r"/v1/files/([^/]+)(/content)?", path):
            file = self.files.get(match[1])
            if file is None:
                return missing
            if method == "DELETE":
                del self.files[match[1]]
                return 200, dict(id=match[1], object="file", deleted=True)
            return 200, file["data"] if match[2] else self.shown(match[1])
        if (method, path) == ("POST", "/v1/batches"):
            assert headers["content-type"] == "application/json"
            asked = json.loads(body)
            assert asked["input_file_id"] in self.files
            name = f"batch_R{self.next()}"
            self.jobs[name] = dict(
                asked, id=name, object="batch", status="validating", created_at=BASE + self.count, output_file_id=None,
                error_file_id=None, errors=None, expires_at=BASE + 86400,
                request_counts=dict(total=0, completed=0, failed=0),
            )
            return 200, self.jobs[name]
        if match := re.fullmatch(r"/v1/batches/([^/]+)(/cancel)?", path):
            job = self.jobs.get(match[1])
            if job is None:
                return missing
            if match[2] and job["status"] in ("validating", "in_progress", "finalizing"):
                job.update(status="cancelling", cancelling_at=BASE + 500_000)
            return 200, job
        return missing

    def shown(self, name):
        return {k: v for k, v in self.files[name].items() if k != "data"}

    # What happens to a job while nobody looks.

    def advance(self, name, rng, status=None):
        """One step, or straight to `status`. Everything random comes from `rng`."""
        job = self.jobs[name]
        if job["status"] in ("completed", "failed", "expired", "cancelled"):
            return
        now = BASE + 600_000
        if status is None:
            following = dict(validating=["in_progress", "in_progress", "failed"], cancelling=["cancelled", "expired"],
                             in_progress=["finalizing", "completed", "expired", "in_progress"],
                             finalizing=["completed", "expired"])
            status = rng.choice(following[job["status"]])
        job["status"] = status
        if status == "failed":
            job.update(failed_at=now, request_counts=dict(total=0, completed=0, failed=0))
            return
        job.setdefault("in_progress_at", BASE + 550_000)
        if status in ("in_progress", "finalizing"):
            rows = self.files[job["input_file_id"]]["data"].splitlines()
            job["request_counts"] = dict(total=len(rows), completed=0, failed=0)
            if rng.random() < 0.3:
                job["usage"] = dict(input_tokens=1, output_tokens=0, total_tokens=1)
            if status == "finalizing":
                job["finalizing_at"] = now - 1
            return
        job[status + "_at"] = now
        rows = [json.loads(row) for row in self.files[job["input_file_id"]]["data"].splitlines()]
        rng.shuffle(rows)
        output, failed, tokens = [], [], [0, 0]
        for row in rows:
            fate = rng.random()
            if status != "completed" and fate < 0.3:
                code = "batch_expired" if status == "expired" else "batch_cancelled"
                failed.append(dict(id="private", custom_id=row["custom_id"], response=None,
                                   error=dict(code=code, message="private words")))
            elif fate < 0.45:
                failed.append(dict(custom_id=row["custom_id"], error=None, response=dict(
                    status_code=rng.choice([400, 429, 500]), request_id="private",
                    body=dict(error=dict(message="private words", type="t", code=None)))))
            else:
                output.append(self.success(row, rng, tokens))
        job["request_counts"] = dict(total=len(rows), completed=len(output), failed=len(failed))
        for kind, lines in (("output", output), ("error", failed)):
            if lines:
                job[kind + "_file_id"] = self.add_file(b"".join(map(line, lines)), "batch_output")
        if rng.random() < 0.5:
            job["model"] = rows[0]["body"]["model"] + rng.choice(["", "-2026-01-02"])
        if rng.random() < 0.6:
            job["usage"] = dict(input_tokens=tokens[0], output_tokens=tokens[1], total_tokens=sum(tokens))
            if rng.random() < 0.7:
                job["usage"].update(input_tokens_details=dict(cached_tokens=0),
                                    output_tokens_details=dict(reasoning_tokens=0, private=1))

    def success(self, row, rng, tokens):
        prompt, body = rng.randint(1, 50), row["body"]
        if row["url"] == CHAT:
            cap = body.get("max_completion_tokens", body.get("max_tokens"))
            completion = rng.randint(0, cap)
            usage = dict(prompt_tokens=prompt, completion_tokens=completion, total_tokens=prompt + completion,
                         prompt_tokens_details=dict(cached_tokens=1))
            text = rng.choice(["hello", "caf\u00e9 \u2713 \U0001f600", "", "a\"b\\c\n\u2028\x7f"])
            message = dict(role="assistant", content=text, refusal=None, annotations=["private"])
            if rng.random() < 0.1:
                message.update(content=None, refusal="No.")
            result = dict(id="private", object="chat.completion", choices=[
                dict(index=0, message=message, logprobs=None, finish_reason=rng.choice(["stop", "length"]))])
        else:
            completion = 0
            usage = dict(prompt_tokens=prompt, total_tokens=prompt)
            size = body.get("dimensions", 4 if "encoding_format" not in body else
                            1536 if body["model"] == "text-embedding-3-small" else 3072)
            vector = [rng.choice([0.25, -1e-7, 1, 1e16, 0.1, rng.random()]) for _ in range(size)]
            if body.get("encoding_format") == "base64":
                import base64
                import struct
                vector = base64.b64encode(struct.pack(f"<{size}f", *vector)).decode()
            result = dict(object="list", data=[dict(object="embedding", index=0, embedding=vector, private=1)])
        tokens[0] += prompt
        tokens[1] += completion
        return dict(id="private", custom_id=row["custom_id"], error=None, response=dict(
            status_code=200, request_id="private", body=dict(model=body["model"], usage=usage, **result)))
