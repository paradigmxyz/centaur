import { createHmac } from 'node:crypto'
import { describe, expect, test } from 'bun:test'
import type { Logger } from 'chat'
import { createMemoryState } from '@chat-adapter/state-memory'
import { createSlackbotV2, MAX_SLACK_WEBHOOK_BODY_BYTES } from '../src/index'
import { resetSlackbotMetricsForTests, slackbotMetrics } from '../src/metrics'

describe('slackbotv2 metrics', () => {
  test('withholds health until state connects', async () => {
    const state = createMemoryState()
    const originalConnect = state.connect.bind(state)
    let releaseConnect!: () => void
    const connectGate = new Promise<void>(resolve => {
      releaseConnect = resolve
    })
    state.connect = async () => {
      await connectGate
      await originalConnect()
    }
    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      recoverRenderObligationsOnStart: false,
      signingSecret: 'secret',
      state
    })

    const notReadyResponse = await bot.app.request('/health')
    expect(notReadyResponse.status).toBe(503)
    await expect(notReadyResponse.json()).resolves.toMatchObject({
      ok: false,
      service: 'slackbotv2',
      database_connected: false,
      database_status: 'connecting'
    })

    releaseConnect()
    const readyResponse = await waitForHealthy(bot)
    expect(readyResponse.status).toBe(200)
    await expect(readyResponse.json()).resolves.toMatchObject({
      ok: true,
      service: 'slackbotv2',
      database_connected: true
    })
  })

  test('serves Prometheus text metrics', async () => {
    resetSlackbotMetricsForTests()
    slackbotMetrics.webhookRequests.inc({
      event_type: 'app_mention',
      outcome: 'success',
      route: '/api/webhooks/slack'
    })
    slackbotMetrics.sessionDelivery.inc({
      delivery_status: 'streamed'
    })

    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      recoverRenderObligationsOnStart: false,
      signingSecret: 'secret',
      state: createMemoryState()
    })

    const response = await bot.app.request('/metrics')
    const body = await response.text()

    expect(response.status).toBe(200)
    expect(response.headers.get('content-type')).toContain('text/plain')
    expect(body).toContain('# HELP slackbotv2_info Static Slackbot v2 service info.')
    expect(body).toContain('slackbotv2_info 1')
    expect(body).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="app_mention",outcome="success"} 1'
    )
    expect(body).toContain(
      'centaur_session_delivery_total{delivery_status="streamed"} 1'
    )
  })

  test('records constant event_type and omits payload fields on signature rejection', async () => {
    resetSlackbotMetricsForTests()
    const logs: Array<{ data?: unknown; level: string; message: string }> = []
    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      logger: captureLogger(logs),
      recoverRenderObligationsOnStart: false,
      signingSecret: 'secret',
      state: createMemoryState()
    })

    const rawBody = JSON.stringify({
      event: {
        channel: 'C-REJECTED',
        ts: '1700000000.000001',
        type: 'custom_event_type'
      },
      event_id: 'Ev-REJECTED',
      team_id: 'T-REJECTED',
      type: 'event_callback'
    })
    const response = await bot.app.request('/api/webhooks/slack', {
      body: rawBody,
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': String(Math.floor(Date.now() / 1000)),
        'x-slack-retry-num': 'invalid-num',
        'x-slack-retry-reason': 'invalid-reason',
        'x-slack-signature': 'v0=0000000000000000000000000000000000000000000000000000000000000000'
      },
      method: 'POST'
    })

    expect(response.status).toBe(401)
    expect(logs.some(entry => entry.message === 'slackbotv2_webhook_received')).toBe(false)
    const serializedLogs = JSON.stringify(logs)
    expect(serializedLogs).not.toContain('custom_event_type')
    expect(serializedLogs).not.toContain('Ev-REJECTED')
    expect(serializedLogs).not.toContain('C-REJECTED')
    expect(serializedLogs).not.toContain('invalid-num')
    expect(serializedLogs).not.toContain('invalid-reason')
    expect(logs.find(entry => entry.message === 'slackbotv2_webhook_signature_rejected')).toEqual(
      expect.objectContaining({
        data: expect.objectContaining({ route: '/api/webhooks/slack' }),
        level: 'warn'
      })
    )

    const metricsBody = await (await bot.app.request('/metrics')).text()
    expect(metricsBody).not.toContain('custom_event_type')
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="unverified",outcome="error"} 1'
    )
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_duration_seconds_count{route="/api/webhooks/slack",event_type="unverified",outcome="error"} 1'
    )
  })

  test('rejects stale signed timestamps before recording webhook telemetry', async () => {
    resetSlackbotMetricsForTests()
    const logs: Array<{ data?: unknown; level: string; message: string }> = []
    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      logger: captureLogger(logs),
      recoverRenderObligationsOnStart: false,
      signingSecret: 'secret',
      state: createMemoryState()
    })

    const rawBody = JSON.stringify({ challenge: 'stale-challenge', type: 'url_verification' })
    const staleTimestamp = String(Math.floor(Date.now() / 1000) - 600)
    const response = await bot.app.request('/api/webhooks/slack', {
      body: rawBody,
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': staleTimestamp,
        'x-slack-signature': signSlackBody('secret', staleTimestamp, rawBody)
      },
      method: 'POST'
    })

    expect(response.status).toBe(401)
    expect(logs.some(entry => entry.message === 'slackbotv2_webhook_received')).toBe(false)
    const metricsBody = await (await bot.app.request('/metrics')).text()
    expect(metricsBody).not.toContain('event_type="url_verification"')
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="unverified",outcome="error"} 1'
    )
  })

  test('validates retry headers on signed requests and bounds verified event_type metric labels', async () => {
    resetSlackbotMetricsForTests()
    const logs: Array<{ data?: unknown; level: string; message: string }> = []
    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      logger: captureLogger(logs),
      recoverRenderObligationsOnStart: false,
      signingSecret: 'secret',
      state: createMemoryState()
    })

    const nowTs = String(Math.floor(Date.now() / 1000))
    const challengeBody = JSON.stringify({ challenge: 'ok-challenge', type: 'url_verification' })
    const invalidRetryResponse = await bot.app.request('/api/webhooks/slack', {
      body: challengeBody,
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': nowTs,
        'x-slack-retry-num': 'not-a-number',
        'x-slack-retry-reason': 'invalid retry reason!',
        'x-slack-signature': signSlackBody('secret', nowTs, challengeBody)
      },
      method: 'POST'
    })
    expect(invalidRetryResponse.status).toBe(200)
    const receivedInvalidRetry = logs.find(entry => entry.message === 'slackbotv2_webhook_received')
    expect(receivedInvalidRetry?.data).toEqual(
      expect.objectContaining({
        route: '/api/webhooks/slack',
        slack_event_type: 'url_verification',
        slack_retry_num: undefined,
        slack_retry_reason: undefined
      })
    )
    expect(JSON.stringify(logs)).not.toContain('not-a-number')
    expect(JSON.stringify(logs)).not.toContain('invalid retry reason!')

    logs.length = 0
    const validRetryResponse = await bot.app.request('/api/webhooks/slack', {
      body: challengeBody,
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': nowTs,
        'x-slack-retry-num': '2',
        'x-slack-retry-reason': 'http_timeout',
        'x-slack-signature': signSlackBody('secret', nowTs, challengeBody)
      },
      method: 'POST'
    })
    expect(validRetryResponse.status).toBe(200)
    const receivedValidRetry = logs.find(entry => entry.message === 'slackbotv2_webhook_received')
    expect(receivedValidRetry?.data).toEqual(
      expect.objectContaining({
        slack_retry_num: '2',
        slack_retry_reason: 'http_timeout'
      })
    )

    const unknownEventBody = JSON.stringify({
      event: { type: 'custom_unrecognized_event_xyz' },
      event_id: 'Ev-custom',
      type: 'event_callback'
    })
    const unknownEventResponse = await bot.app.request('/api/webhooks/slack', {
      body: unknownEventBody,
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': nowTs,
        'x-slack-signature': signSlackBody('secret', nowTs, unknownEventBody)
      },
      method: 'POST'
    })
    expect(unknownEventResponse.status).toBe(200)

    const metricsBody = await (await bot.app.request('/metrics')).text()
    expect(metricsBody).not.toContain('custom_unrecognized_event_xyz')
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="url_verification",outcome="success"} 2'
    )
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="other",outcome="success"} 1'
    )
  })

  test('rejects oversized webhook bodies with 413 before signature verification', async () => {
    resetSlackbotMetricsForTests()
    const logs: Array<{ data?: unknown; level: string; message: string }> = []
    const bot = createSlackbotV2({
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      logger: captureLogger(logs),
      recoverRenderObligationsOnStart: false,
      signingSecret: 'secret',
      state: createMemoryState()
    })

    const headerRejected = await bot.app.request('/api/webhooks/slack', {
      body: '{}',
      headers: {
        'content-length': String(MAX_SLACK_WEBHOOK_BODY_BYTES + 1),
        'content-type': 'application/json'
      },
      method: 'POST'
    })
    expect(headerRejected.status).toBe(413)

    const chunk = new Uint8Array(64 * 1024)
    const totalChunks = Math.ceil((MAX_SLACK_WEBHOOK_BODY_BYTES + 1) / chunk.byteLength)
    let emittedChunks = 0
    const streamedBody = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (emittedChunks >= totalChunks) {
          controller.close()
          return
        }
        emittedChunks += 1
        controller.enqueue(chunk)
      }
    })
    const streamRejected = await bot.app.request('/api/slack/events', {
      body: streamedBody,
      headers: { 'content-type': 'application/json' },
      method: 'POST'
    })
    expect(streamRejected.status).toBe(413)
    expect(logs.some(entry => entry.message === 'slackbotv2_webhook_received')).toBe(false)
    expect(logs.some(entry => entry.message === 'slackbotv2_webhook_signature_rejected')).toBe(false)

    const metricsBody = await (await bot.app.request('/metrics')).text()
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="unverified",outcome="error"} 1'
    )
    expect(metricsBody).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/slack/events",event_type="unverified",outcome="error"} 1'
    )
  })
})

function signSlackBody(secret: string, timestamp: string, rawBody: string): string {
  const digest = createHmac('sha256', secret)
    .update(`v0:${timestamp}:${rawBody}`)
    .digest('hex')
  return `v0=${digest}`
}

function captureLogger(
  logs: Array<{ data?: unknown; level: string; message: string }>
): Logger {
  const logger: Logger = {
    debug: (message, data) => {
      logs.push({ data, level: 'debug', message })
    },
    info: (message, data) => {
      logs.push({ data, level: 'info', message })
    },
    warn: (message, data) => {
      logs.push({ data, level: 'warn', message })
    },
    error: (message, data) => {
      logs.push({ data, level: 'error', message })
    },
    child: () => logger
  }
  return logger
}

async function waitForHealthy(bot: ReturnType<typeof createSlackbotV2>): Promise<Response> {
  for (let attempt = 0; attempt < 20; attempt++) {
    const response = await bot.app.request('/health')
    if (response.status === 200) return response
    await sleep(5)
  }
  return bot.app.request('/health')
}

function sleep(ms: number): Promise<void> {
  return new Promise(resolve => setTimeout(resolve, ms))
}
