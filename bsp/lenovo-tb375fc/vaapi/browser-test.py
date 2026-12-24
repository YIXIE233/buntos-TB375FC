#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: MIT
"""Plays videos in a Chromium-based browser and says which decoder it used, over the DevTools protocol.

browser-test.py [options] <file or folder or URL>... -- <browser> [browser options...]
  --seconds N    how long each video plays (6)
  --seek         jump around in the video while it plays
  --shot DIR     stop in the middle of the video and save what the page shows, one PNG for each video: to compare
                 hardware with software (--disable-accelerated-video-decode)
  --size WxH     size of the video on the page (960x540)
  --sound        the video is not muted, so the browser shows up as a media player (MPRIS)
  --need-panel   stop the browser at once when the built-in screen is off (needed on the tablet)

The browser gets a new profile in a temporary folder. One line for each video: decoder, whether it is hardware, frames
shown and dropped, CPU time of all browser processes in one second of play, and errors.
"""
import base64, glob, http.server, json, os, re, shutil, signal, socket, struct, subprocess, sys, tempfile, threading, time
import urllib.request

TICK = os.sysconf("SC_CLK_TCK")


class CDP:
    """A DevTools connection; events are kept in s.events"""

    def __init__(s, url):
        host, path = url.split("/", 3)[2:]
        h, p = host.split(":")
        s.sock = socket.create_connection((h, int(p)), 10)
        s.buf, s.n, s.events = b"", 0, []
        key = base64.b64encode(os.urandom(16)).decode()
        s.sock.sendall((f"GET /{path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        while b"\r\n\r\n" not in s.buf:
            s.buf += s.sock.recv(65536)
        s.buf = s.buf.split(b"\r\n\r\n", 1)[1]

    def _need(s, n):
        while len(s.buf) < n:
            d = s.sock.recv(1 << 20)
            if not d:
                raise EOFError("the browser closed the connection")
            s.buf += d
        r, s.buf = s.buf[:n], s.buf[n:]
        return r

    def _recv(s):
        m = b""
        while True:
            h = s._need(2)
            n = h[1] & 127
            if n == 126:
                n = struct.unpack(">H", s._need(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", s._need(8))[0]
            p = s._need(n)
            if h[0] & 15 == 9:
                continue
            m += p
            if h[0] & 128:
                return json.loads(m)

    def call(s, method, timeout=20, **kw):
        s.n += 1
        d = json.dumps({"id": s.n, "method": method, "params": kw}).encode()
        n = len(d)
        head = b"\x81" + (bytes([128 | n]) if n < 126 else b"\xfe" + struct.pack(">H", n) if n < 65536 else
                          b"\xff" + struct.pack(">Q", n))
        s.sock.sendall(head + bytes(4) + d)
        s.sock.settimeout(timeout)
        while True:
            m = s._recv()
            if m.get("id") == s.n:
                if "error" in m:
                    raise RuntimeError(m["error"])
                return m["result"]
            s.events.append(m)

    def js(s, e):
        r = s.call("Runtime.evaluate", expression=e, awaitPromise=True, returnByValue=True)
        if "exceptionDetails" in r:
            raise RuntimeError(r["exceptionDetails"].get("exception", r["exceptionDetails"]))
        return r["result"].get("value")


PAGE = """<!doctype html><title>video test</title><style>body{margin:0;background:#444}video{display:block}</style>
<video id=v %s autoplay loop width=%s height=%s src="/f/%s"></video>"""


class Files(http.server.BaseHTTPRequestHandler):
    """The page and the videos, with byte ranges, which seeking needs"""
    files, size, sound, protocol_version = {}, ("960", "540"), "muted", "HTTP/1.1"

    def log_message(s, *a):
        pass

    def do_GET(s):
        kind, _, name = s.path[1:].partition("/")
        if kind == "p" and name in s.files:
            b = (PAGE % (s.sound, *s.size, name)).encode()
            s.send_response(200)
            s.send_header("Content-Type", "text/html")
            s.send_header("Content-Length", str(len(b)))
            s.end_headers()
            s.wfile.write(b)
            return
        if kind != "f" or name not in s.files:
            s.send_response(404)
            s.send_header("Content-Length", "0")
            s.end_headers()
            return
        with open(s.files[name], "rb") as f:
            total = os.fstat(f.fileno()).st_size
            m = re.match(r"bytes=(\d+)-(\d*)", s.headers.get("Range", ""))
            a, b = (int(m[1]), int(m[2]) if m[2] else total - 1) if m else (0, total - 1)
            s.send_response(206 if m else 200)
            s.send_header("Content-Type", "video/webm" if name.endswith("webm") else "video/mp4")
            s.send_header("Accept-Ranges", "bytes")
            s.send_header("Content-Length", str(b - a + 1))
            if m:
                s.send_header("Content-Range", f"bytes {a}-{b}/{total}")
            s.end_headers()
            f.seek(a)
            left = b - a + 1
            try:
                while left > 0 and (d := f.read(min(left, 1 << 20))):
                    s.wfile.write(d)
                    left -= len(d)
            except (BrokenPipeError, ConnectionResetError):
                pass


def tree(pid):
    """The process and all its children"""
    kids = {}
    for p in glob.glob("/proc/[0-9]*/stat"):
        try:
            f = open(p).read().rsplit(")", 1)[1].split()
        except OSError:
            continue
        kids.setdefault(int(f[1]), []).append((int(p.split("/")[2]), int(f[11]) + int(f[12])))
    out, todo = {}, [pid]
    while todo:
        for k, t in kids.get(todo.pop(), []):
            out[k] = t
            todo.append(k)
    return out


def cpu(pid):
    return sum(tree(pid).values()) / TICK


def panel_on():
    s = [open(p).read().strip() for p in glob.glob("/sys/class/drm/card*-DSI-1/enabled")]
    return s == ["enabled"]


def main():
    opt = {"seconds": 6.0, "seek": False, "shot": None, "size": "960x540", "sound": False, "need-panel": False}
    args = sys.argv[1:]
    if "--" not in args:
        sys.exit(__doc__)
    what, browser = args[:args.index("--")], args[args.index("--") + 1:]
    names = []
    while what:
        a = what.pop(0)
        if a.startswith("--"):
            k = a[2:]
            opt[k] = True if isinstance(opt[k], bool) else type(opt[k] or "")(what.pop(0))
        elif os.path.isdir(a):
            names += sorted(f for f in glob.glob(a + "/*") if not f.endswith(".log"))
        else:
            names.append(a)
    if opt["need-panel"] and not panel_on():
        sys.exit("the built-in screen is off: no test, a decoder that starts now can reset the tablet")
    Files.files = {os.path.basename(f): f for f in names if "://" not in f}
    Files.size = opt["size"].split("x")
    http.server.ThreadingHTTPServer.handle_error = lambda *a: None     # a browser drops connections when it seeks
    Files.sound = "" if opt["sound"] else "muted"
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Files)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    signal.signal(signal.SIGTERM, lambda *a: sys.exit("stopped"))     # and take the browser along
    prof = tempfile.mkdtemp(prefix="browser-test-")
    log = open(os.environ.get("BROWSER_LOG", os.devnull), "w")
    b = subprocess.Popen(browser + [f"--user-data-dir={prof}", "--remote-debugging-port=0", "--no-first-run",
                                    "--no-default-browser-check", "--autoplay-policy=no-user-gesture-required",
                                    "--password-store=basic", "about:blank"], stdout=log, stderr=log, start_new_session=True)
    done = threading.Event()

    def kill():
        try:
            os.killpg(b.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def guard():
        while not done.wait(0.1):
            if not panel_on():
                print("the built-in screen went off: browser killed", flush=True)
                kill()
                return

    if opt["need-panel"]:
        threading.Thread(target=guard, daemon=True).start()
    bad = 0
    try:
        port = None
        for _ in range(200):
            try:
                port = open(prof + "/DevToolsActivePort").read().split()[0]
                break
            except (OSError, IndexError):
                if b.poll() is not None:
                    sys.exit(f"the browser ended with {b.returncode}")
                time.sleep(0.1)
        if not port:
            sys.exit("the browser did not start")
        page = [t for t in json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=10)) if t["type"] == "page"][0]
        c = CDP(page["webSocketDebuggerUrl"])
        c.call("Page.enable")
        c.call("Media.enable")
        if opt["shot"]:
            os.makedirs(opt["shot"], exist_ok=True)
        for f in names:
            c.events.clear()
            name = os.path.basename(f)
            c.call("Page.navigate", url=f if "://" in f else f"http://127.0.0.1:{srv.server_port}/p/{name}")
            time.sleep(1.5)
            t0, c0 = time.time(), cpu(b.pid)
            n = 0
            while time.time() - t0 < opt["seconds"]:
                time.sleep(0.5)
                if opt["seek"]:
                    n += 1
                    c.js("(v=>{if(v&&v.duration)v.currentTime=v.duration*%f})(document.querySelector('video'))" % (n * 0.37 % 0.9))
            used = (cpu(b.pid) - c0) / (time.time() - t0)
            q = c.js("""(()=>{const v=document.querySelector('video');if(!v)return null;const q=v.getVideoPlaybackQuality();
                return {t:v.currentTime,n:q.totalVideoFrames,d:q.droppedVideoFrames,w:v.videoWidth,h:v.videoHeight,
                    e:v.error&&v.error.message,p:v.paused}})()""")
            if opt["shot"]:
                c.js('''new Promise(d=>{const v=document.querySelector('video');if(!v||!v.duration)return d();v.pause();
                    v.onseeked=()=>requestAnimationFrame(()=>requestAnimationFrame(d));setTimeout(d,5000);
                    v.currentTime=(Math.floor(v.duration*15)+.5)/30})''')
                time.sleep(0.3)
                with open(f"{opt['shot']}/{name}.png", "wb") as o:
                    o.write(base64.b64decode(c.call("Page.captureScreenshot", format="png")["data"]))
            prop, err = {}, []
            for e in c.events:
                p = e.get("params", {})
                if e.get("method") == "Media.playerPropertiesChanged":
                    prop.update({x["name"]: x["value"] for x in p["properties"]})
                elif e.get("method") == "Media.playerErrorsRaised":
                    err += [json.dumps(x)[:300] for x in p["errors"]]
                elif e.get("method") == "Media.playerMessagesLogged":
                    err += [x["message"][:300] for x in p["messages"] if x["level"] in ("error", "warning")]
            hw = prop.get("kIsPlatformVideoDecoder") == "true"
            bad += not hw or not q or bool(q["e"])
            q = q or {}
            print(f"{'HW' if hw else 'sw'}  {name}: {prop.get('kVideoDecoderName')}, {q.get('w')}x{q.get('h')}, "
                  f"{q.get('n')} frames, {q.get('d')} dropped, {used * 1000:.0f} ms CPU/s"
                  + (f", ERROR {q['e']}" if q.get("e") else ""), flush=True)
            for e in dict.fromkeys(err):
                print("      " + e, flush=True)
    except (EOFError, ConnectionError, TimeoutError) as e:
        print("lost the browser:", e)
        bad += 1
    finally:
        done.set()
        kill()
        b.wait()
        time.sleep(0.3)
        shutil.rmtree(prof, ignore_errors=True)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
