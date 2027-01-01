// Node 22+, run after building the service and production UI.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'

const host = '127.0.0.1'
const fixture = name => new URL(name, import.meta.url)
const json = path => readFile(path, 'utf8').then(JSON.parse)
const timeout = () => AbortSignal.timeout(10000)

async function freePort() {
  const server = createServer().listen(0, host)
  await once(server, 'listening')
  const { port } = server.address()
  server.close()
  await once(server, 'close')
  return port
}

async function websocket(base, instance) {
  const ws = new WebSocket(base.replace('http:', 'ws:') + '/ws')
  const signal = timeout()
  try {
    await once(ws, 'open', { signal })
    const replies = {}
    await new Promise((resolve, reject) => {
      signal.onabort = () => reject(Error('WS replies missing: ' + Object.keys(replies)))
      ws.onmessage = ({data}) => {
        if (typeof data !== 'string') return
        const msg = JSON.parse(data)
        if (msg.type === 'version' || msg.type === 'pong') replies[msg.type] = msg
        if (replies.version && replies.pong) resolve()
      }
      ws.send(JSON.stringify({ action: 'version', instance_id: 'fixture-peer' }))
      ws.send(JSON.stringify({ action: 'ping' }))
    })
    assert.equal(replies.version.instance_id, instance)
    return replies
  } finally {
    ws.close()
  }
}

async function mcp(base) {
  const headers = { 'Content-Type': 'application/json', Accept: 'application/json, text/event-stream' }
  let seq = 0
  async function rpc(method, params, notify = false) {
    const id = notify ? undefined : ++seq
    const response = await fetch(base + '/mcp', {
      method: 'POST', headers, signal: timeout(),
      body: JSON.stringify({ jsonrpc: '2.0', method, params, id }),
    })
    assert.equal(response.status, notify ? 202 : 200, method)
    if (notify) return
    if (method === 'initialize') {
      const session = response.headers.get('mcp-session-id')
      assert.ok(session)
      headers['Mcp-Session-Id'] = session
    }
    const data = (await response.text()).split(/\r?\n/).find(line => /^data:\s*\{/.test(line))
    assert.ok(data, method)
    const msg = JSON.parse(data.slice(5))
    assert.equal(msg.id, id)
    if (method === 'prompts/get' && params.name === 'missing') {
      assert.equal(msg.error?.code, -32602)
      assert.equal(msg.error.message, 'Unknown prompt: missing')
      return
    }
    assert.ok(msg.result, method)
    return msg.result
  }
  const init = await rpc('initialize', {
    protocolVersion: '2024-11-05', capabilities: {}, clientInfo: { name: 'baseline', version: '1' },
  })
  await rpc('notifications/initialized', {}, true)
  const { tools } = await rpc('tools/list', {})
  const { prompts } = await rpc('prompts/list', {})
  for (const prompt of prompts) {
    const { messages } = await rpc('prompts/get', { name: prompt.name })
    assert.deepEqual(prompt.arguments, [])
    const source = prompt.name === 'serial_usage_guide'
      ? '../../crates/server/src/usage.md'
      : '../../skills/serial-studio-script/SKILL.md'
    const expected = await readFile(fixture(source), 'utf8')
    assert.equal(messages[0]?.content?.text?.replaceAll('\r\n', '\n'), expected.replaceAll('\r\n', '\n'))
  }
  await rpc('prompts/get', { name: 'missing' })
  // Discovery and dispatch are independent. A hidden legacy alias is still callable.
  const alias = await rpc('tools/call', { name: 'serial_list_scripts', arguments: {} })
  assert.ok(!alias.isError)
  assert.ok(!tools.some(tool => tool.name === 'serial_list_scripts'))
  const name = 'serial_get_script'
  const call = await rpc('tools/call', { name, arguments: {} })
  assert.ok(!call.isError)
  const end = await fetch(base + '/mcp', { method: 'DELETE', headers, signal: timeout() })
  assert.ok(end.ok)
  return {
    server: init.serverInfo, protocol: init.protocolVersion,
    tools: tools.map(t => t.name).sort(), prompts: prompts.map(p => p.name).sort(),
    name, call, deleteStatus: end.status,
  }
}

async function capture(name) {
  const dir = await mkdtemp(join(tmpdir(), 'split-baseline-'))
  let child
  try {
    const port = await freePort()
    const base = 'http://' + host + ':' + port
    const instance = 'fixture-' + name
    await writeFile(join(dir, 'settings.json'), JSON.stringify({
      instance_id: instance, ws_host: host, ws_port: port, telnet_port: 0,
    }))
    const bin = resolve(process.env.SPLIT_BIN_DIR || join(process.env.CARGO_TARGET_DIR || 'target', 'debug'),
      name + (process.platform === 'win32' ? '.exe' : ''))
    const args = ['--host', host, '--port', String(port), '--telnet-port', '0']
    child = spawn(bin, args, { windowsHide: true, stdio: ['ignore', 'ignore', 'inherit'],
      env: { ...process.env, SERIAL_STUDIO_CONFIG_DIR: dir } })
    await once(child, 'spawn')
    for (let i = 0; ; i++) {
      assert.equal(child.exitCode, null, name + ' exited during startup')
      const home = await fetch(base, { signal: timeout() }).catch(() => null)
      if (home) {
        assert.match(await home.text(), /<script[^>]+src=/)
        break
      }
      if (i >= 100) throw Error(name + ' startup timed out')
      await delay(100)
    }
    console.log('Checking', name)
    const ws = await websocket(base, instance)
    const ports = await fetch(base + '/api/ports', { signal: timeout() })
    assert.ok(Array.isArray(await ports.json()))
    return { ws, portsStatus: ports.status, mcp: await mcp(base) }
  } finally {
    if (child?.pid && child.exitCode === null && child.signalCode === null) {
      const exit = once(child, 'exit', { signal: timeout() })
      child.kill()
      await exit
    }
    await rm(dir, { recursive: true, force: true, maxRetries: 3 })
  }
}

const snapshot = { ss: await capture('ss-server') }
if (process.argv.includes('--record')) {
  await writeFile(fixture('contracts.json'), JSON.stringify(snapshot, null, 2) + '\n')
} else {
  const expected = await json(fixture('contracts.json'))
  // Keep the recorded snapshot intact across ordinary version bumps.
  const { version } = await json(fixture('../../crates/tauri-app/tauri.conf.json'))
  expected.ss.ws.version.version = version
  expected.ss.mcp.server.version = version
  assert.deepEqual(snapshot, expected)
  console.log('ss-server contracts match')
}
