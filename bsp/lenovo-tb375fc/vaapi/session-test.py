#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: MIT
"""Two videos in one Chromium-based browser, while the decoder has room for one: which player gets the hardware?

session-test.py <first video> <second video> [case...] -- <browser> [browser options...]

One line for each case and player: decoder, hardware or not, frames shown, errors. It needs the built-in screen, and stops
the browser at once when that goes off. The cases are in CASES below.
"""
import glob, http.server, importlib.util, json, os, shutil, signal, subprocess, sys, tempfile, threading, time
import urllib.request

here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("bt", here + "/browser-test.py")
bt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bt)

JS = """document.body.innerHTML='';window.add=(n,u)=>{const v=document.createElement('video');v.id=n;v.muted=true;v.loop=true;
v.width=640;v.height=360;v.src=u;document.body.append(v);v.play().catch(()=>{});return n};window.el=n=>document.getElementById(n);
window.gone=n=>{const v=el(n);v.pause();v.removeAttribute('src');v.load();v.remove()};0"""
# steps: a string runs in the page (A and B are the addresses of the videos), a number waits so many seconds
CASES = {
    "same": ["add('a',A)", 3, "el('a').src=B;el('a').play();0", 3],
    "replaced": ["add('a',A)", 3, "gone('a');add('b',B)", 3],
    "ended": ["add('a',A);el('a').loop=false;el('a').currentTime=1e6;0", 3, "add('b',B)", 3],
    "paused": ["add('a',A)", 3, "el('a').pause()", 2, "add('b',B)", 3],
    "resumed": ["add('a',A)", 3, "el('a').pause()", 1, "add('b',B)", 3, "el('b').pause()", 1, "el('a').play();0", 3, "el('a').pause()", 1,
                "el('b').play();0", 3],
    "resumed-both": ["add('a',A)", 3, "el('a').pause()", 1, "add('b',B)", 3, "el('a').play();0", 3],
    "long": ["add('a',A)", 10, "el('a').pause()", 1, "add('b',B)", 3, "el('b').pause()", 1, "el('a').play();0", 3],
    "idle": ["add('a',A)", 3, "el('a').pause()", 13, "el('a').play();0", 3],
    "preview": ["add('a',A)", 3, "add('b',B)", 3, "gone('b')", 3],
}


def main():
    args = sys.argv[1:]
    if "--" not in args or args.index("--") < 2:
        sys.exit(__doc__)
    what, browser = args[:args.index("--")], args[args.index("--") + 1:]
    if not bt.panel_on():
        sys.exit("the built-in screen is off: no test, a decoder that starts now can reset the tablet")
    a, b = what[:2]
    bt.Files.files = {"a" + os.path.splitext(a)[1]: a, "b" + os.path.splitext(b)[1]: b, "none": "/dev/null"}
    http.server.ThreadingHTTPServer.handle_error = lambda *x: None
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), bt.Files)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    signal.signal(signal.SIGTERM, lambda *x: sys.exit("stopped"))
    prof = tempfile.mkdtemp(prefix="session-test-")
    log = open(os.environ.get("BROWSER_LOG", os.devnull), "w")
    p = subprocess.Popen(browser + [f"--user-data-dir={prof}", "--remote-debugging-port=0", "--no-first-run",
                                    "--no-default-browser-check", "--autoplay-policy=no-user-gesture-required",
                                    "--password-store=basic", "about:blank"], stdout=log, stderr=log, start_new_session=True)
    done, bad = threading.Event(), 0

    def kill():
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def guard():
        while not done.wait(0.1):
            if not bt.panel_on():
                print("the built-in screen went off: browser killed", flush=True)
                kill()
                return

    threading.Thread(target=guard, daemon=True).start()
    try:
        for _ in range(200):
            try:
                port = open(prof + "/DevToolsActivePort").read().split()[0]
                break
            except (OSError, IndexError):
                time.sleep(0.1)
        page = [t for t in json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=10)) if t["type"] == "page"][0]
        c = bt.CDP(page["webSocketDebuggerUrl"])
        c.call("Page.enable")
        c.call("Media.enable")
        base = f"http://127.0.0.1:{srv.server_port}"
        names = [f"{base}/f/{n}" for n in list(bt.Files.files)[:2]]
        for case in what[2:] or CASES:
            c.call("Page.navigate", url=base + "/p/none")
            time.sleep(1)
            c.events.clear()
            c.js(JS)
            for s in CASES[case]:
                if isinstance(s, str):
                    c.js(f"((A,B)=>{{return {s.replace(';', ',').rstrip(',')}}})({json.dumps(names[0])},{json.dumps(names[1])})")
                else:
                    time.sleep(s)
            q = c.js("""JSON.stringify([...document.querySelectorAll('video')].map(v=>{const q=v.getVideoPlaybackQuality();
                return `${v.id}: ${v.paused?'paused':'plays'} at ${v.currentTime.toFixed(1)}, ${q.totalVideoFrames} frames, ${q.droppedVideoFrames} dropped`
                +(v.error?' ERROR '+v.error.message:'')}))""")
            players = {}
            for e in c.events:
                x = e.get("params", {})
                pl = players.setdefault(x.get("playerId"), [[], []]) if x.get("playerId") else None
                if e.get("method") == "Media.playerPropertiesChanged":
                    for y in x["properties"]:
                        if y["name"] == "kVideoDecoderName" and y["value"] and pl[0][-1:] != [y["value"]]:
                            pl[0].append(y["value"])
                elif e.get("method") == "Media.playerErrorsRaised":
                    pl[1] += [json.dumps(y)[:200] for y in x["errors"]]
            dec = [" then ".join(v[0]) + (" ERROR " + v[1][0] if v[1] else "") for v in players.values() if v[0] or v[1]]
            bad += any("ERROR" in x for x in dec + json.loads(q))
            print(f"{case}: decoders {' | '.join(dec)}\n    " + "\n    ".join(json.loads(q)), flush=True)
    except (EOFError, ConnectionError, TimeoutError) as e:
        print("lost the browser:", e)
        bad += 1
    finally:
        done.set()
        kill()
        p.wait()
        time.sleep(0.3)
        shutil.rmtree(prof, ignore_errors=True)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
