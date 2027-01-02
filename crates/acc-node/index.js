'use strict'

const native = require(`./acc.${process.platform}-${process.arch}.node`)

/** Moves the `[Kind]` the native side puts first in a message to `code`. */
function coded(err) {
  if (err instanceof Error) {
    const m = /^\[([A-Za-z]+)\] /.exec(err.message)
    if (m) {
      err.code = m[1]
      err.message = err.message.slice(m[0].length)
    }
  }
  return err
}

function wrap(fn) {
  return function (...args) {
    let out
    try {
      out = fn.apply(this, args)
    } catch (err) {
      throw coded(err)
    }
    return out instanceof Promise ? out.catch((err) => Promise.reject(coded(err))) : out
  }
}

for (const cls of [native.SshHost, native.RemoteSession, native.FlowEngine, native.AccSyncStore]) {
  for (const name of Object.getOwnPropertyNames(cls.prototype)) {
    const d = Object.getOwnPropertyDescriptor(cls.prototype, name)
    if (name !== 'constructor' && typeof d.value === 'function') {
      Object.defineProperty(cls.prototype, name, { ...d, value: wrap(d.value) })
    }
  }
}

class SshHost extends native.SshHost {
  constructor(config) {
    try {
      super(config)
    } catch (err) {
      throw coded(err)
    }
  }
}

class FlowEngine extends native.FlowEngine {
  constructor(runId, workflow, inputs, traceContext) {
    try {
      super(runId, workflow, inputs, traceContext)
    } catch (err) {
      throw coded(err)
    }
  }
  static restore(snapshot) {
    try {
      return native.FlowEngine.restore(snapshot)
    } catch (err) {
      throw coded(err)
    }
  }
}

class AccSyncStore extends native.AccSyncStore {
  constructor() {
    try {
      super()
    } catch (err) {
      throw coded(err)
    }
  }
  static restore(snapshot) {
    try {
      return native.AccSyncStore.restore(snapshot)
    } catch (err) {
      throw coded(err)
    }
  }
}

const parseWorkflow = wrap(native.parseWorkflow)
const validateWorkflow = wrap(native.validateWorkflow)
const workflowToYaml = wrap(native.workflowToYaml)

/** Code-first composable workflow builders producing canonical `acc-flow` IR objects. */
const flow = {
  workflow(name, options) {
    return { schema_version: 1, name, ...options }
  },
  agent(id, harness, options) {
    return { kind: 'agent', id, harness, ...options }
  },
  shell(id, command, options) {
    return { kind: 'shell', id, command, ...options }
  },
  worktree(id, body, options) {
    return { kind: 'worktree', id, body, ...options }
  },
  retry(id, maxRetries, body) {
    return { kind: 'retry', id, max_retries: maxRetries, body }
  },
  merge(id, body, options) {
    return { kind: 'merge', id, body, ...options }
  },
  sequence(id, steps) {
    return { kind: 'sequence', id, steps }
  },
  parallel(id, branches, options) {
    return { kind: 'parallel', id, branches, ...options }
  },
  map(id, itemsFrom, body, options) {
    return { kind: 'map', id, items_from: itemsFrom, body, ...options }
  },
  gate(id, prompt) {
    return { kind: 'gate', id, prompt }
  },
  parse: parseWorkflow,
  validate: validateWorkflow,
  toYaml: workflowToYaml,
}

module.exports = {
  SshHost,
  RemoteSession: native.RemoteSession,
  FlowEngine,
  AccSyncStore,
  flow,
  parseWorkflow,
  validateWorkflow,
  workflowToYaml,
  generateKey: wrap(native.generateKey),
  newSessionId: wrap(native.newSessionId),
  harnesses: native.harnesses,
}
