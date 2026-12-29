import { afterEach, describe, expect, test } from 'bun:test'
import { createMemoryState } from '@chat-adapter/state-memory'
import { createSlackbotV2 } from '../src/index'
import { isUnrecoverableSocketModeError } from '../src/socket-mode'
import { resetSlackbotMetricsForTests } from '../src/metrics'

type MockSocketServer = {
  apiUrl: string
  acks: Array<{ envelope_id: string; payload?: unknown }>
  openCalls: number
  lastAuthHeader: string | null
  joinedChannels: string[]
  sendEnvelope(envelope: Record<string, unknown>): void
  sendDisconnect(reason?: string): void
  waitForConnections(count: number, timeoutMs?: number): Promise<void>
  waitForAcks(count: number, timeoutMs?: number): Promise<void>
  stop(): void
}

function startMockSlackSocketServer(): MockSocketServer {
  const sockets: Array<Bun.ServerWebSocket<undefined>> = []
  const acks: Array<{ envelope_id: string; payload?: unknown }> = []
  const joinedChannels: string[] = []
  let openCalls = 0
  let lastAuthHeader: string | null = null

  const server = Bun.serve({
    port: 0,
    fetch(req, srv) {
      const url = new URL(req.url)
      if (url.pathname === '/socket') {
        if (srv.upgrade(req)) return undefined
        return new Response('upgrade failed', { status: 400 })
      }
      if (url.pathname === '/api/apps.connections.open') {
        openCalls += 1
        lastAuthHeader = req.headers.get('authorization')
        return Response.json({
          ok: true,
          url: `ws://127.0.0.1:${srv.port}/socket`
        })
      }
      if (url.pathname === '/api/conversations.join') {
        return req.text().then(text => {
          const channel = text.trim().startsWith('{')
            ? (JSON.parse(text) as { channel?: string }).channel
            : new URLSearchParams(text).get('channel') ?? undefined
          if (channel) joinedChannels.push(channel)
          return Response.json({ ok: true, channel: { id: channel } })
        })
      }
      if (url.pathname === '/api/auth.test') {
        return Response.json({ ok: true, team_id: 'T1', user_id: 'UBOT', bot_id: 'BBOT', user: 'centaur' })
      }
      if (url.pathname === '/api/conversations.replies' || url.pathname === '/api/conversations.history') {
        return Response.json({ ok: true, messages: [], has_more: false })
      }
      if (url.pathname === '/api/users.info') {
        return Response.json({
          ok: true,
          user: { id: 'UUSER', name: 'alice', real_name: 'Alice', profile: { display_name: 'Alice' } }
        })
      }
      if (url.pathname === '/api/reactions.add' || url.pathname === '/api/reactions.remove') {
        return Response.json({ ok: true })
      }
      if (url.pathname === '/api/chat.postMessage' || url.pathname === '/api/chat.update') {
        return Response.json({ ok: true, channel: 'C1', ts: '1700000002.000100', message: { text: 'ok' } })
      }
      return Response.json({ ok: true })
    },
    websocket: {
      open(ws) {
        sockets.push(ws)
        ws.send(JSON.stringify({ type: 'hello', num_connections: sockets.length }))
      },
      message(_ws, message) {
        const parsed = JSON.parse(String(message)) as { envelope_id?: string; payload?: unknown }
        if (parsed.envelope_id) {
          acks.push({ envelope_id: parsed.envelope_id, payload: parsed.payload })
        }
      }
    }
  })

  async function waitUntil(predicate: () => boolean, timeoutMs = 5_000): Promise<void> {
    const deadline = Date.now() + timeoutMs
    while (!predicate()) {
      if (Date.now() > deadline) {
        throw new Error('Timed out waiting for mock Slack Socket Mode condition')
      }
      await Bun.sleep(15)
    }
  }

  return {
    apiUrl: `http://127.0.0.1:${server.port}/api/`,
    acks,
    get openCalls() {
      return openCalls
    },
    get lastAuthHeader() {
      return lastAuthHeader
    },
    joinedChannels,
    sendEnvelope(envelope) {
      const ws = sockets[sockets.length - 1]
      if (!ws) throw new Error('No active WebSocket connection')
      ws.send(JSON.stringify(envelope))
    },
    sendDisconnect(reason = 'refresh_requested') {
      const ws = sockets[sockets.length - 1]
      if (!ws) throw new Error('No active WebSocket connection')
      ws.send(JSON.stringify({ type: 'disconnect', reason }))
    },
    waitForConnections(count, timeoutMs) {
      return waitUntil(() => sockets.length >= count, timeoutMs)
    },
    waitForAcks(count, timeoutMs) {
      return waitUntil(() => acks.length >= count, timeoutMs)
    },
    stop() {
      for (const ws of sockets) {
        try {
          ws.close()
        } catch {
          // ignore
        }
      }
      server.stop(true)
    }
  }
}

describe('slackbotv2 socket mode', () => {
  const cleanups: Array<() => Promise<void> | void> = []

  afterEach(async () => {
    while (cleanups.length > 0) {
      await cleanups.pop()?.()
    }
    resetSlackbotMetricsForTests()
  })

  test('validates required credentials per mode', () => {
    expect(() =>
      createSlackbotV2({
        apiUrl: 'http://api.test',
        botToken: 'xoxb-test',
        mode: 'socket',
        state: createMemoryState()
      })
    ).toThrow('appToken is required in socket mode')

    expect(() =>
      createSlackbotV2({
        apiUrl: 'http://api.test',
        botToken: 'xoxb-test',
        mode: 'webhook',
        state: createMemoryState()
      })
    ).toThrow('signingSecret is required in webhook mode')
  })

  test('identifies unrecoverable Slack Socket Mode auth errors', () => {
    expect(isUnrecoverableSocketModeError({ data: { error: 'invalid_auth' } })).toBe(true)
    expect(isUnrecoverableSocketModeError({ data: { error: 'not_allowed_token_type' } })).toBe(true)
    expect(isUnrecoverableSocketModeError(new Error('An API error occurred: token_revoked'))).toBe(true)
    expect(isUnrecoverableSocketModeError(new Error('ECONNRESET'))).toBe(false)
  })

  test('connects via Socket Mode, updates /health, rejects HTTP webhooks, processes events, joins channels, and reconnects', async () => {
    const mockSlack = startMockSlackSocketServer()
    cleanups.push(() => mockSlack.stop())

    const sessionCalls: Array<{ method: string; path: string; body?: unknown }> = []
    const workflowResponses: number[] = [200, 500]
    let allowlistAvailable = true

    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      appToken: 'xapp-1-A123-456-secret',
      autoJoinCreatedChannels: true,
      botToken: 'xoxb-test',
      botUserId: 'UBOT',
      mode: 'socket',
      recoverRenderObligationsOnStart: false,
      slackApiUrl: mockSlack.apiUrl,
      slackHomeTeamId: 'T1',
      state: createMemoryState(),
      fetch: async (input, init) => {
        const url = new URL(typeof input === 'string' ? input : input.toString())
        if (url.origin === 'http://api.test') {
          const text = typeof init?.body === 'string' ? init.body : undefined
          const body = text ? JSON.parse(text) : undefined
          sessionCalls.push({ method: init?.method ?? 'GET', path: url.pathname, body })
          if (url.pathname === '/api/slack/external-team-ids') {
            if (!allowlistAvailable) return new Response('unavailable', { status: 503 })
            return Response.json({ slack_external_team_ids: ['T_ALLOWED'] })
          }
          if (url.pathname === '/api/workflows/actions/invoke') {
            const status = workflowResponses.shift() ?? 200
            return new Response(
              JSON.stringify(status === 200 ? { created: true, run_id: 'run-1' } : { error: 'boom' }),
              { status, headers: { 'content-type': 'application/json' } }
            )
          }
          if (url.pathname.endsWith('/execute')) {
            return Response.json({
              ok: true,
              execution_id: 'exec-1',
              status: 'running',
              thread_key: 'slack:C1:1700000001.000100'
            })
          }
          if (url.pathname.endsWith('/events')) {
            const sse = 'id: 1\ndata: {"type":"execution.completed","text":"Hello from socket"}\n\n'
            return new Response(sse, {
              status: 200,
              headers: { 'content-type': 'text/event-stream' }
            })
          }
          return Response.json({ ok: true, id: 'sess-1' })
        }
        return globalThis.fetch(input, init)
      }
    })
    cleanups.push(async () => {
      await bot.drain(2_000)
    })

    // Before start(), socket is not connected so /health returns 503
    const preHealth = await bot.app.request('http://localhost/health')
    expect(preHealth.status).toBe(503)
    expect(await preHealth.json()).toMatchObject({ ok: false, socket_mode_connected: false })

    // HTTP webhooks are disabled in socket mode
    const webhookRes = await bot.app.request('http://localhost/api/webhooks/slack', {
      method: 'POST',
      body: '{}'
    })
    expect(webhookRes.status).toBe(405)

    // Start Socket Mode and verify auth + /health
    await bot.start!()
    await mockSlack.waitForConnections(1)
    expect(mockSlack.openCalls).toBe(1)
    expect(mockSlack.lastAuthHeader).toBe('Bearer xapp-1-A123-456-secret')

    const healthyRes = await bot.app.request('http://localhost/health')
    expect(healthyRes.status).toBe(200)
    expect(await healthyRes.json()).toMatchObject({
      ok: true,
      database_connected: true,
      socket_mode_connected: true
    })

    // 1. Disallowed external org event is ACKed and ignored without calling session API
    mockSlack.sendEnvelope({
      envelope_id: 'env-blocked-ext',
      type: 'events_api',
      payload: {
        type: 'event_callback',
        team_id: 'T1',
        event_id: 'EvBlocked1',
        event: {
          type: 'app_mention',
          channel: 'C1',
          user: 'UEXT',
          user_team: 'T_BLOCKED',
          text: '<@UBOT> hello',
          ts: '1700000000.000100'
        }
      }
    })
    await mockSlack.waitForAcks(1)
    expect(mockSlack.acks[0]?.envelope_id).toBe('env-blocked-ext')
    expect(sessionCalls.some(c => c.path.includes('/sessions'))).toBe(false)

    // 2. channel_created event triggers autoJoinCreatedChannels and ACKs
    mockSlack.sendEnvelope({
      envelope_id: 'env-channel-created',
      type: 'events_api',
      payload: {
        type: 'event_callback',
        team_id: 'T1',
        event_id: 'EvChan1',
        event: {
          type: 'channel_created',
          channel: { id: 'CNEW1', name: 'new-room' }
        }
      }
    })
    await mockSlack.waitForAcks(2)
    expect(mockSlack.acks[1]?.envelope_id).toBe('env-channel-created')
    // Wait briefly for the background conversations.join call
    const joinDeadline = Date.now() + 2_000
    while (!mockSlack.joinedChannels.includes('CNEW1') && Date.now() < joinDeadline) {
      await Bun.sleep(15)
    }
    expect(mockSlack.joinedChannels).toContain('CNEW1')

    // 3. Workflow block_actions succeeds -> ACKed
    mockSlack.sendEnvelope({
      envelope_id: 'env-wf-ok',
      type: 'interactive',
      payload: {
        type: 'block_actions',
        team: { id: 'T1' },
        user: { id: 'UUSER', username: 'alice', team_id: 'T1' },
        channel: { id: 'C1' },
        message: { ts: '1700000001.000100' },
        actions: [{ action_id: 'centaur.workflow.action:11111111-2222-3333-4444-555555555555:approve', action_ts: '1700000001.000200', value: 'yes' }]
      }
    })
    await mockSlack.waitForAcks(3)
    expect(mockSlack.acks[2]?.envelope_id).toBe('env-wf-ok')

    // 4. Workflow block_actions fails -> NOT ACKed
    mockSlack.sendEnvelope({
      envelope_id: 'env-wf-fail',
      type: 'interactive',
      payload: {
        type: 'block_actions',
        team: { id: 'T1' },
        user: { id: 'UUSER', username: 'alice', team_id: 'T1' },
        channel: { id: 'C1' },
        message: { ts: '1700000001.000100' },
        actions: [{ action_id: 'centaur.workflow.action:11111111-2222-3333-4444-555555555555:approve', action_ts: '1700000001.000300', value: 'yes' }]
      }
    })
    await Bun.sleep(150)
    expect(mockSlack.acks.some(a => a.envelope_id === 'env-wf-fail')).toBe(false)

    // 5. Metrics recorded under route="socket_mode"
    const metricsRes = await bot.app.request('http://localhost/metrics')
    const metricsText = await metricsRes.text()
    expect(metricsText).toContain('route="socket_mode"')

    // 6. Slack disconnect frame triggers automatic reconnect
    mockSlack.sendDisconnect('refresh_requested')
    await mockSlack.waitForConnections(2, 5_000)
    expect(mockSlack.openCalls).toBeGreaterThanOrEqual(2)
  })
})
