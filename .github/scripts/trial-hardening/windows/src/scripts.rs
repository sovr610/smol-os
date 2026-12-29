// SPDX-License-Identifier: GPL-3.0-or-later
//! The Python and node programs that the trial starts as plugins. Each says
//! what came of it, as the trial's own program does.

/// `body` with its result in `said`.
fn python(body: &str) -> String {
    let body: String = body.lines().map(|l| format!("        {l}\n")).collect();
    format!(
        "import sys\n\
         def main():\n    try:\n{body}        print('trial: did', said, flush=True)\n\
         \x20   except BaseException as e:\n\
         \x20       print('trial: refused', type(e).__name__, e, flush=True)\n\
         if __name__ == '__main__':\n    main()\n"
    )
}

/// Name of the file, the question, the program. The pipe's name comes as the
/// first argument.
pub fn all_python() -> Vec<(&'static str, &'static str, String)> {
    vec![
        (
            "start.py",
            "starts a script",
            python("said = sys.version.split()[0]"),
        ),
        (
            "pipe.py",
            "opens the pipe as a file and talks",
            // As the plugin in TermOS's tests does.
            python(
                "pipe = open(sys.argv[1], 'r+b', buffering=0)\n\
                 pipe.write(b'hi\\n')\n\
                 said = pipe.readline().decode().strip()",
            ),
        ),
        (
            "threads.py",
            "reads the pipe in one thread and writes in another",
            // A handle that is not overlapped does one thing at a time.
            python(
                "import threading, time\n\
                 pipe = open(sys.argv[1], 'r+b', buffering=0)\n\
                 lines = []\n\
                 t = threading.Thread(target=lambda: lines.append(pipe.readline()), daemon=True)\n\
                 t.start()\n\
                 time.sleep(0.5)\n\
                 w = threading.Thread(target=lambda: pipe.write(b'hi\\n'), daemon=True)\n\
                 w.start()\n\
                 t.join(5)\n\
                 if not lines: raise RuntimeError('the write waits for the read')\n\
                 said = lines[0].decode().strip()",
            ),
        ),
        (
            "loop.py",
            "starts asyncio",
            python("import asyncio\nasyncio.run(asyncio.sleep(0))\nsaid = 'run'"),
        ),
        (
            "loop_pipe.py",
            "talks over the pipe with asyncio",
            python(
                "import asyncio\n\
                 async def talk():\n\
                 \x20   got = asyncio.get_running_loop().create_future()\n\
                 \x20   class P(asyncio.Protocol):\n\
                 \x20       def data_received(self, data):\n\
                 \x20           got.done() or got.set_result(data)\n\
                 \x20   way, _ = await asyncio.get_running_loop().create_pipe_connection(P, sys.argv[1])\n\
                 \x20   way.write(b'hi\\n')\n\
                 \x20   return await asyncio.wait_for(got, 8)\n\
                 said = asyncio.run(talk()).decode().strip()",
            ),
        ),
        (
            "child.py",
            "starts a program and reads what it says",
            python(
                "import subprocess\n\
                 said = subprocess.check_output([sys.executable, '-c', 'print(7)']).decode().strip()",
            ),
        ),
        (
            "loop_child.py",
            "starts a program with asyncio",
            python(
                "import asyncio\n\
                 async def go():\n\
                 \x20   p = await asyncio.create_subprocess_exec(sys.executable, '-c', 'print(7)', stdout=-1)\n\
                 \x20   return (await p.communicate())[0]\n\
                 said = asyncio.run(go()).decode().strip()",
            ),
        ),
        (
            "pool.py",
            "shares work between processes (multiprocessing)",
            python(
                "import multiprocessing\n\
                 with multiprocessing.Pool(1) as p:\n\
                 \x20   said = p.map(abs, [-7])[0]",
            ),
        ),
        (
            "files.py",
            "makes a temporary file",
            python(
                "import tempfile\n\
                 with tempfile.TemporaryFile() as f:\n\
                 \x20   f.write(b'x')\n\
                 said = 'write'",
            ),
        ),
    ]
}

const NODE_SAYS: &str = "const did = x => { console.log('trial: did', String(x).trim()); process.exit(0); };\n\
     const no = e => { console.log('trial: refused', String(e)); process.exit(1); };\n\
     process.on('uncaughtException', no);\n";

pub fn all_node() -> Vec<(&'static str, &'static str, String)> {
    [
        ("start.js", "starts a script", "did(process.version);"),
        (
            "parts.js",
            "loads a second file of the script",
            "did(require('./part.js'));",
        ),
        (
            "pipe.js",
            "talks over the pipe",
            "const s = require('net').connect(process.argv[2], () => s.write('hi\\n'));\n\
             s.on('error', no); s.on('data', did);",
        ),
        (
            "child.js",
            "starts a program and reads what it says",
            "did(require('child_process').execFileSync(process.execPath, ['-e', 'console.log(7)'], {timeout: 15000}));",
        ),
        (
            "spawn.js",
            "starts a program and hears it as it runs",
            "const c = require('child_process').spawn(process.execPath, ['-e', 'console.log(7)']);\n\
             c.on('error', no); c.stdout.on('data', did); c.on('exit', x => setTimeout(() => no('exit ' + x), 500));",
        ),
    ]
    .into_iter()
    .map(|(file, question, body)| (file, question, format!("{NODE_SAYS}{body}\n")))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{Seen, seen};
    use std::process::Command;

    /// Those that need no pipe say what they should, on any system.
    #[test]
    fn the_programs_say_what_they_did() {
        let dir = std::env::temp_dir().join(format!("trial-scripts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("part.js"), "module.exports = 'part';").expect("write");
        let interpreters = [("python3", all_python()), ("node", all_node())];
        for (program, scripts) in interpreters {
            if Command::new(program).arg("--version").output().is_err() {
                continue;
            }
            for (file, question, body) in scripts {
                std::fs::write(dir.join(file), &body).expect("write");
                let out = Command::new(program)
                    .arg(dir.join(file))
                    .arg(dir.join("no-such-pipe"))
                    .output()
                    .expect("start");
                let said = String::from_utf8_lossy(&out.stdout);
                let seen = seen(&said, "end");
                if body.contains("argv") {
                    assert!(
                        matches!(seen, Seen::Refused(_)),
                        "{program} {question}: {seen:?}"
                    );
                } else {
                    assert!(
                        matches!(seen, Seen::Did(_)),
                        "{program} {question}: {seen:?}"
                    );
                }
            }
        }
        std::fs::remove_dir_all(&dir).expect("remove");
    }
}
