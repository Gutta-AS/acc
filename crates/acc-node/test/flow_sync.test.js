'use strict'

const test = require('node:test')
const assert = require('node:assert')
const os = require('node:os')
const { SshHost, FlowEngine, AccSyncStore, flow } = require('..')

const T = { timeout: 30_000 }

test('builds, validates, and YAML-roundtrips composable workflows in JS code', () => {
  const worker = flow.worktree(
    'worker_wt',
    flow.retry(
      'worker_retry',
      1,
      flow.sequence('worker_seq', [
        flow.agent('worker', 'opencode', {
          model: 'deepseek/deepseek-chat',
          prompt: 'Implement {{item.title}}',
        }),
        flow.shell('verify', 'echo ok'),
      ]),
    ),
  )

  const wf = flow.workflow('code-first-swarm', {
    description: 'Built purely in JavaScript',
    inputs: { task: { description: 'Task', required: true } },
    root: flow.sequence('pipeline', [
      flow.agent('plan', 'claude', { model: 'claude-opus-4-6', prompt: 'Plan: {{inputs.task}}' }),
      flow.gate('approve', 'Approve plan?\n{{steps.plan.text}}'),
      flow.merge('integrate', flow.map('swarm', 'steps.plan.json', worker, { max_concurrency: 2 }), {
        strategy: 'squash',
      }),
    ]),
  })

  flow.validate(wf)
  const yaml = flow.toYaml(wf)
  assert.match(yaml, /name: code-first-swarm/)
  assert.match(yaml, /kind: merge/)
  const parsed = flow.parse(yaml)
  assert.strictEqual(parsed.name, 'code-first-swarm')
  assert.strictEqual(parsed.root.kind, 'sequence')

  assert.throws(
    () =>
      flow.validate(
        flow.workflow('bad', {
          root: flow.sequence('dup', [flow.shell('same', 'echo 1'), flow.shell('same', 'echo 2')]),
        }),
      ),
    (e) => e.code === 'InvalidArgument',
  )
})

test('drives sans-IO FlowEngine with timing, traceContext, and snapshot/restore', () => {
  const wf = flow.workflow('sans-io-demo', {
    root: flow.sequence('root', [
      flow.agent('plan', 'claude', { prompt: 'Plan {{inputs.name}}' }),
      flow.shell('check', 'echo {{steps.plan.text}}'),
    ]),
  })

  const traceCtx = { traceparent: '00-abc-def-01' }
  const engine = new FlowEngine('node-run-1', wf, { name: 'acc' }, traceCtx)
  assert.strictEqual(engine.runId, 'node-run-1')
  assert.deepStrictEqual(engine.traceContext(), traceCtx)

  const a1 = engine.poll(1000)
  assert.strictEqual(a1.length, 1)
  assert.strictEqual(a1[0].action, 'run_agent')
  assert.strictEqual(a1[0].labels.traceparent, '00-abc-def-01')
  assert.strictEqual(a1[0].labels['acc.flow.run'], 'node-run-1')

  // Snapshot and restore mid-flight
  const restored = FlowEngine.restore(engine.snapshot())
  restored.complete(
    { task_id: a1[0].task_id, outcome: { outcome: 'agent_completed', text: 'ready' } },
    1250,
  )

  const a2 = restored.poll(1300)
  assert.strictEqual(a2.length, 1)
  assert.strictEqual(a2[0].action, 'run_shell')
  restored.complete(
    { task_id: a2[0].task_id, outcome: { outcome: 'shell_completed', stdout: 'ready', stderr: '', exit_code: 0 } },
    1400,
  )
  assert.deepStrictEqual(restored.poll(1400), [])
  assert.strictEqual(restored.isFinished(), true)
  assert.strictEqual(restored.status(), 'completed')

  const planTrace = restored.traces().find((t) => t.instance_id === 'root/plan')
  assert.strictEqual(planTrace.parent_instance_id, 'root')
  assert.strictEqual(planTrace.started_at_ms, 1000)
  assert.strictEqual(planTrace.finished_at_ms, 1250)
})

test('SshHost.local().runFlow executes code-built Sequence -> Gate -> Retry -> Map with live events', T, async () => {
  const wf = flow.workflow('node-live-swarm', {
    inputs: { tag: { default: 'js' } },
    root: flow.sequence('pipe', [
      flow.shell('produce', `printf '["one","two"]'`, { output: 'json' }),
      flow.gate('approve', 'Proceed with {{steps.produce.json}}?'),
      flow.retry(
        'flaky_retry',
        1,
        flow.shell(
          'flaky',
          `if [ "{{retry.attempt}}" = "1" ]; then echo fail >&2; exit 1; else printf "ok-{{retry.attempt}}"; fi`,
        ),
      ),
      flow.map(
        'workers',
        'steps.produce.json',
        flow.shell('work', `printf "{{inputs.tag}}:{{item}}"`),
        { max_concurrency: 2 },
      ),
      flow.shell('final', `printf "{{steps.flaky_retry.text}}|{{steps.workers.text}}"`),
    ]),
  })

  const host = SshHost.local()
  const seen = []
  const report = await host.runFlow(
    'node-live-1',
    wf,
    {
      cwd: os.tmpdir(),
      inputs: { tag: 'ts' },
      traceContext: { traceparent: '00-node-test-01' },
      autoApproveGates: false,
      gateDecisions: { approve: { approved: true, feedback: 'ship it' } },
    },
    (ev) => seen.push(ev),
  )

  assert.strictEqual(report.status, 'completed')
  assert.strictEqual(report.trace_context.traceparent, '00-node-test-01')
  assert.ok(report.started_at_ms > 0)
  assert.ok(report.finished_at_ms >= report.started_at_ms)
  assert.match(report.output.text, /ok-2/)
  assert.match(report.output.text, /ts:one/)
  assert.match(report.output.text, /ts:two/)

  // Allow non-blocking ThreadsafeFunction callbacks a tick to flush
  await new Promise((r) => setTimeout(r, 20))
  assert.ok(seen.some((e) => e.event === 'flow_started'))
  assert.ok(seen.some((e) => e.event === 'action_dispatched'))
  assert.ok(seen.some((e) => e.event === 'task_finished'))
  assert.ok(seen.some((e) => e.event === 'flow_finished'))
})

test('AccSyncStore mirrors server messages, mutations, attention inbox, and snapshots in Node', () => {
  const hub = new AccSyncStore()
  const seq1 = hub.applyPatches([
    { op: 'host_upsert', id: 'local', label: 'Local', dest: 'localhost', connection: { status: 'connected' } },
  ])
  assert.strictEqual(seq1, 1)

  const replies = hub.handleClientMsg({ type: 'subscribe', cursor: 0 }, 100)
  assert.strictEqual(replies.length, 1)
  assert.strictEqual(replies[0].type, 'snapshot')

  const client = new AccSyncStore()
  assert.strictEqual(client.applyServerMsg(replies[0]), 1)
  assert.strictEqual(client.state().hosts.local.label, 'Local')
  assert.deepStrictEqual(client.attention(), [])
  assert.deepStrictEqual(client.sessionOffsets('local'), {})

  const frame = client.enqueueMutation('op-1', { kind: 'refresh_host', host_id: 'local' }, 200)
  assert.strictEqual(frame.type, 'dispatch')
  assert.strictEqual(frame.op_id, 'op-1')

  const restored = AccSyncStore.restore(client.snapshot())
  assert.strictEqual(restored.seq(), client.seq())
  assert.deepStrictEqual(restored.state(), client.state())
})
