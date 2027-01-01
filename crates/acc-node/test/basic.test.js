'use strict'

const test = require('node:test')
const assert = require('node:assert')
const { spawn, execFileSync } = require('node:child_process')
const { existsSync, mkdtempSync, rmSync, writeFileSync } = require('node:fs')
const net = require('node:net')
const os = require('node:os')
const { join } = require('node:path')
const { SshHost, generateKey, newSessionId, harnesses } = require('..')

const T = { timeout: 30_000 }

test('generates keys that load as a login', () => {
  const key = generateKey('nudge@test')
  assert.match(key.publicKey, /^ssh-ed25519 \S+ nudge@test$/)
  assert.match(key.privateKey, /BEGIN OPENSSH PRIVATE KEY/)
  new SshHost({ host: 'h', user: 'u', auth: { privateKey: key.privateKey }, hostKey: { acceptAny: true } })
})

test('makes session ids and lists the harnesses', () => {
  assert.match(newSessionId('claude', Buffer.alloc(15, 7)), /^claude-[a-z2-7]{24}$/)
  assert.deepStrictEqual(
    harnesses().map((h) => h.harness),
    ['claude', 'codex', 'cursor', 'copilot', 'pi', 'opencode', 'antigravity', 'vibe'],
  )
  assert.deepStrictEqual(
    harnesses().find((h) => h.harness === 'cursor').programs,
    ['agent', 'cursor-agent', 'grok'],
  )
})

test('errors carry the kind as code', () => {
  assert.throws(
    () => new SshHost({ host: 'h', user: 'u', auth: {}, hostKey: { acceptAny: true } }),
    (e) => e.code === 'InvalidArgument' && /exactly one/.test(e.message),
  )
  assert.throws(
    () => newSessionId('emacs', Buffer.alloc(15)),
    (e) => e.code === 'InvalidArgument',
  )
})

/** A throwaway sshd on localhost that lets `publicKey` in, as acc-ssh's tests run one. */
async function sshd(t, publicKey) {
  const bin = ['/usr/sbin/sshd', '/usr/bin/sshd', '/usr/local/sbin/sshd', '/opt/homebrew/sbin/sshd'].find(existsSync)
  if (!bin) {
    if (process.env.ACC_REQUIRE_SSHD) throw new Error('sshd is required')
    return null
  }
  const dir = mkdtempSync(join(os.tmpdir(), 'acc-node-sshd-'))
  execFileSync('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-f', join(dir, 'host')])
  writeFileSync(join(dir, 'authorized_keys'), publicKey + '\n')
  const fingerprint = execFileSync('ssh-keygen', ['-lf', join(dir, 'host.pub')]).toString().split(/\s+/)[1]
  const port = await new Promise((resolve) => {
    const s = net.createServer().listen(0, '127.0.0.1', () => {
      const { port } = s.address()
      s.close(() => resolve(port))
    })
  })
  writeFileSync(
    join(dir, 'sshd_config'),
    `Port ${port}\nListenAddress 127.0.0.1\nHostKey ${dir}/host\nAuthorizedKeysFile ${dir}/authorized_keys\n` +
      `PasswordAuthentication no\nKbdInteractiveAuthentication no\nStrictModes no\nPidFile ${dir}/pid\nLogLevel ERROR\n`,
  )
  const child = spawn(bin, ['-D', '-e', '-f', join(dir, 'sshd_config')], { stdio: 'ignore' })
  t.after(() => {
    child.kill()
    rmSync(dir, { recursive: true, force: true })
  })
  for (let i = 0; i < 100; i++) {
    const up = await new Promise((resolve) => {
      const c = net.connect(port, '127.0.0.1', () => (c.end(), resolve(true))).on('error', () => resolve(false))
    })
    if (up) break
    await new Promise((r) => setTimeout(r, 50))
  }
  return { port, fingerprint }
}

test('logs in with its own key, checks the host key, runs scripts and lists sessions', T, async (t) => {
  const key = generateKey('nudge@test')
  const server = await sshd(t, key.publicKey)
  if (!server) return t.skip('sshd not installed')
  const config = (hostKey) => ({
    host: '127.0.0.1',
    port: server.port,
    user: os.userInfo().username,
    auth: { privateKey: key.privateKey },
    hostKey,
    connectTimeoutMs: 5000,
  })

  // Trust on first use: connect accepting any key, then pin what it showed.
  const first = new SshHost(config({ acceptAny: true }))
  await first.connect()
  assert.strictEqual(first.hostKeyFingerprint(), server.fingerprint)
  await first.disconnect()

  const host = new SshHost(config({ fingerprints: [server.fingerprint] }))
  const out = await host.exec('read x; echo "got $x"; echo oops >&2; exit 3', Buffer.from('hi\n'))
  assert.strictEqual(out.stdout.toString(), 'got hi\n')
  assert.strictEqual(out.stderr.toString(), 'oops\n')
  assert.strictEqual(out.exitCode, 3)
  assert.ok(Array.isArray(await host.probe()))
  assert.ok(Array.isArray(await host.listSessions()))
  await host.disconnect()

  const wrong = new SshHost(config({ fingerprints: ['SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'] }))
  await assert.rejects(wrong.connect(), (e) => e.code === 'HostKeyRejected')
})

test('reaches this machine without a login', T, async () => {
  const host = SshHost.local()
  assert.strictEqual(host.isLocal(), true)
  await host.connect()
  const out = await host.exec('echo "$HOME"')
  assert.strictEqual(out.stdout.toString().trim(), os.homedir())
  assert.strictEqual(out.exitCode, 0)
  assert.ok(Array.isArray(await host.listSessions()))
})

const { readFileSync, statSync, mkdirSync } = require('node:fs')

/** Waits until `check()` is truthy, polling. */
async function until(check, ms = 10_000) {
  const end = Date.now() + ms
  for (;;) {
    const v = await check()
    if (v) return v
    if (Date.now() > end) throw new Error('timed out')
    await new Promise((r) => setTimeout(r, 20))
  }
}

test('launches a full LaunchRequest and records it in spec.json', T, async (t) => {
  const host = SshHost.local()
  const id = `t-node-launch-${process.pid}`
  const out = mkdtempSync(join(os.tmpdir(), 'acc-node-launch-'))
  t.after(() => rmSync(out, { recursive: true, force: true }))
  // Stands in for Claude: records its arguments and the MCP config, then echoes its input.
  const fake =
    `printf '%s\\n' "$@" >${out}/args; ` +
    `for a; do case $a in --mcp-config=*) cat "\${a#--mcp-config=}" >${out}/seen ;; esac; done; exec cat`
  /** @type {import('..').LaunchRequest} */
  const request = {
    harness: 'claude',
    cwd: os.tmpdir(),
    model: null,
    permission: 'plan',
    title: 'From planui',
    prompt: 'hello there',
    labels: { ticket: 'PLA-1' },
    launcher: { prefix: ['sh', '-c', fake, 'x'], program: null, args: [] },
    worktree: null,
    sandbox: null,
    require_sandbox: false,
    deny_instead_of_prompting: true,
    system_prompt: 'Be brief.',
    mcp_servers: [
      { name: 'planui', url: 'https://planui.example/mcp', headers: { Authorization: 'Bearer s3cret' } },
      { name: 'local', command: 'sh', args: ['-c', 'true'], env: { K: 'v' } },
    ],
    spend_cap: { amount: 2.5, unit: 'usd' },
  }
  const session = await host.launch(id, request, 'planui')
  await assert.rejects(host.launch(id, request, null), (e) => e.code === 'Remote', 'already running')
  t.after(async () => {
    await session.stop().catch(() => {})
    await until(async () => (await session.status()).status !== 'alive')
    await host.removeSession(id)
  })
  assert.strictEqual(session.id, id)
  assert.strictEqual(session.harness, 'claude')
  assert.strictEqual(session.sandbox(), null)
  assert.ok(Array.isArray(session.items()))

  const args = await until(() => existsSync(join(out, 'args')) && readFileSync(join(out, 'args'), 'utf8'))
  const config = join(os.homedir(), '.acc', 's', id, 'mcp.json')
  assert.ok(args.split('\n').includes(`--mcp-config=${config}`), args)
  assert.ok(args.includes('--permission-mode') && args.includes('Be brief.'), args)
  assert.ok(args.includes('--max-budget-usd=2.5'), args)
  assert.ok(!args.includes('s3cret'), 'no header on the command line')
  assert.strictEqual(statSync(config).mode & 0o777, 0o600)
  const seen = JSON.parse(readFileSync(join(out, 'seen'), 'utf8'))
  assert.deepStrictEqual(seen.mcpServers.planui, {
    type: 'http',
    url: 'https://planui.example/mcp',
    headers: { Authorization: 'Bearer s3cret' },
  })

  const listed = (await host.listSessions()).find((s) => s.id === id)
  const spec = listed.spec
  assert.strictEqual(spec.title, 'From planui')
  assert.strictEqual(spec.permission, 'plan')
  assert.deepStrictEqual(spec.labels, request.labels)
  assert.deepStrictEqual(spec.launcher, request.launcher)
  assert.strictEqual(spec.system_prompt, request.system_prompt)
  assert.strictEqual(spec.deny_instead_of_prompting, true)
  assert.deepStrictEqual(spec.mcp_servers, request.mcp_servers)
  assert.deepStrictEqual(spec.spend_cap, request.spend_cap)
  assert.strictEqual(spec.require_sandbox, undefined)
})

test('launch refuses what the core or the harness cannot take', T, async () => {
  const host = SshHost.local()
  await assert.rejects(
    host.launch(`t-node-bad-${process.pid}`, {
      harness: 'pi',
      cwd: '/tmp',
      mcp_servers: [{ name: 'planui', url: 'https://planui.example/mcp' }],
    }),
    (e) => e.code === 'Driver',
  )
  await assert.rejects(
    host.launch(`t-node-bad-${process.pid}`, { harness: 'claude', cwd: '/tmp', require_sandbox: true }),
    (e) => e.code === 'InvalidArgument',
  )
  await assert.rejects(
    host.launch(`t-node-bad-${process.pid}`, { harness: 'claude', cwd: '/tmp', mcp_servers: [{ name: 'x' }] }),
    (e) => e.code === 'InvalidArgument',
  )
  await assert.rejects(host.launch('bad id', { harness: 'claude', cwd: '/tmp' }), (e) => e.code === 'InvalidArgument')
})

test('probes the sandbox, and a required one is applied or refused accordingly', T, async (t) => {
  const host = SshHost.local()
  const probe = await host.probeSandbox()
  assert.ok(['bwrap', 'seatbelt', 'none'].includes(probe.type), JSON.stringify(probe))
  const id = `t-node-sbx-${process.pid}`
  const launching = host.launch(id, {
    harness: 'claude',
    cwd: os.tmpdir(),
    launcher: { prefix: ['sh', '-c', 'exec cat', 'x'] },
    sandbox: {},
    require_sandbox: true,
  })
  if (probe.type === 'none') {
    await assert.rejects(launching, (e) => e.code === 'SandboxUnavailable')
    await host.removeSession(id).catch(() => {})
    return
  }
  const session = await launching
  t.after(async () => {
    await session.stop().catch(() => {})
    await until(async () => (await session.status()).status !== 'alive')
    await host.removeSession(id)
  })
  assert.deepStrictEqual(session.sandbox(), probe)
  const spec = (await host.listSessions()).find((s) => s.id === id).spec
  assert.strictEqual(spec.require_sandbox, true)
  assert.strictEqual(spec.launch.sandbox.required, true)
})

test('adds a worktree from a fetched base on a named branch', T, async (t) => {
  const host = SshHost.local()
  const dir = mkdtempSync(join(os.tmpdir(), 'acc-node-wt-'))
  const name = `t-node-wt-${process.pid}`
  const git = (cwd, ...args) =>
    execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@t', ...args], { cwd }).toString().trim()
  mkdirSync(join(dir, 'up'))
  git(join(dir, 'up'), 'init', '-q', '-b', 'main')
  writeFileSync(join(dir, 'up', 'a.txt'), 'one\n')
  git(join(dir, 'up'), 'add', '-A')
  git(join(dir, 'up'), 'commit', '-qm', 'one')
  git(dir, 'clone', '-q', join(dir, 'up'), 'clone')
  writeFileSync(join(dir, 'up', 'a.txt'), 'two\n')
  git(join(dir, 'up'), 'commit', '-qam', 'two')
  const newer = git(join(dir, 'up'), 'rev-parse', 'HEAD')
  const added = await host.addWorktree(join(dir, 'clone'), name, { base: null, branch: 'planui/pla-1', fetch: true })
  t.after(async () => {
    await host.exec(`git -C '${join(dir, 'clone')}' worktree remove --force "$HOME/.acc/w/${name}"; rm -f "$HOME/.acc/w/${name}.meta"`)
    rmSync(dir, { recursive: true, force: true })
  })
  assert.strictEqual(added.branch, 'planui/pla-1')
  assert.strictEqual(added.path, join(os.homedir(), '.acc', 'w', name))
  assert.strictEqual(git(added.path, 'rev-parse', 'HEAD'), newer)
  assert.strictEqual(git(added.path, 'branch', '--show-current'), 'planui/pla-1')
  const meta = readFileSync(join(os.homedir(), '.acc', 'w', `${name}.meta`), 'utf8').split('\n')
  assert.strictEqual(meta[2], 'planui/pla-1')
  // Reused as it is, without options.
  assert.deepStrictEqual(await host.addWorktree(join(dir, 'clone'), name), added)
  await assert.rejects(host.addWorktree(dir, '../x'), (e) => e.code === 'InvalidArgument')
  await assert.rejects(host.addWorktree(os.tmpdir(), `${name}-norepo`), (e) => e.code === 'Remote')
})

/** A SOCKS5 proxy (no auth, CONNECT) that records the targets it was asked for. */
async function socks5(t) {
  const asked = []
  const server = net.createServer((c) => {
    c.once('data', () => {
      c.write(Buffer.from([5, 0]))
      c.once('data', (req) => {
        let host, at
        if (req[3] === 1) {
          host = [...req.subarray(4, 8)].join('.')
          at = 8
        } else {
          host = req.subarray(5, 5 + req[4]).toString()
          at = 5 + req[4]
        }
        const port = req.readUInt16BE(at)
        asked.push(`${host}:${port}`)
        const up = net.connect(port, host, () => {
          c.write(Buffer.from([5, 0, 0, 1, 127, 0, 0, 1, 0, 0]))
          c.pipe(up).pipe(c)
        })
        up.on('error', () => c.destroy())
        c.on('error', () => up.destroy())
      })
    })
  })
  await new Promise((r) => server.listen(0, '127.0.0.1', r))
  t.after(() => server.close())
  return { port: server.address().port, asked }
}

test('dials through a SOCKS5 proxy', T, async (t) => {
  assert.throws(
    () => new SshHost({ host: 'h', user: 'u', auth: { password: 'p' }, hostKey: { acceptAny: true }, proxy: { socks5: '' } }),
    (e) => e.code === 'InvalidArgument',
  )
  const key = generateKey('nudge@test')
  const server = await sshd(t, key.publicKey)
  if (!server) return t.skip('sshd not installed')
  const proxy = await socks5(t)
  const host = new SshHost({
    host: 'localhost',
    port: server.port,
    user: os.userInfo().username,
    auth: { privateKey: key.privateKey },
    hostKey: { fingerprints: [server.fingerprint] },
    connectTimeoutMs: 5000,
    proxy: { socks5: `127.0.0.1:${proxy.port}` },
  })
  const out = await host.exec('echo via-socks')
  assert.strictEqual(out.stdout.toString(), 'via-socks\n')
  assert.deepStrictEqual(proxy.asked, [`localhost:${server.port}`])
  await host.disconnect()
})
