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

  test('keeps webhook telemetry bounded on rejected and verified requests', async () => {
    resetSlackbotMetricsForTests()
    const { bot, logs } = createTestBot()
    const nowTs = String(Math.floor(Date.now() / 1000))

    // Invalid signature: 401, no received log, constant event_type
    const rejected = await bot.app.request('/api/webhooks/slack', {
      body: JSON.stringify({ event: { type: 'custom_event' }, event_id: 'Ev-1', type: 'event_callback' }),
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': nowTs,
        'x-slack-retry-num': 'bad',
        'x-slack-retry-reason': 'bad reason!',
        'x-slack-signature': 'v0=00'
      },
      method: 'POST'
    })
    expect(rejected.status).toBe(401)
    expect(logs.some(e => e.message === 'slackbotv2_webhook_received')).toBe(false)
    expect(JSON.stringify(logs)).not.toContain('custom_event')

    // Signed challenge with invalid retry headers: drops invalid retry headers
    const challenge = JSON.stringify({ challenge: 'ok', type: 'url_verification' })
    const signed = await bot.app.request('/api/webhooks/slack', {
      body: challenge,
      headers: {
        'content-type': 'application/json',
        'x-slack-request-timestamp': nowTs,
        'x-slack-retry-num': 'bad',
        'x-slack-retry-reason': 'bad reason!',
        'x-slack-signature': signSlackBody('secret', nowTs, challenge)
      },
      method: 'POST'
    })
    expect(signed.status).toBe(200)
    expect(logs.find(e => e.message === 'slackbotv2_webhook_received')?.data).toMatchObject({
      slack_event_type: 'url_verification',
      slack_retry_num: undefined,
      slack_retry_reason: undefined
    })

    // Signed unknown event type: mapped to "other" in metrics
    const unknown = JSON.stringify({ event: { type: 'unrecognized_evt' }, type: 'event_callback' })
    expect(
      (await bot.app.request('/api/webhooks/slack', {
        body: unknown,
        headers: {
          'content-type': 'application/json',
          'x-slack-request-timestamp': nowTs,
          'x-slack-signature': signSlackBody('secret', nowTs, unknown)
        },
        method: 'POST'
      })).status
    ).toBe(200)

    const metrics = await (await bot.app.request('/metrics')).text()
    expect(metrics).not.toContain('custom_event')
    expect(metrics).not.toContain('unrecognized_evt')
    expect(metrics).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="unverified",outcome="error"} 1'
    )
    expect(metrics).toContain(
      'slackbotv2_slack_webhook_requests_total{route="/api/webhooks/slack",event_type="other",outcome="success"} 1'
    )
  })

  test('rejects oversized webhook bodies with 413', async () => {
    resetSlackbotMetricsForTests()
    const { bot } = createTestBot()
    const oversized = await bot.app.request('/api/webhooks/slack', {
      body: 'x'.repeat(MAX_SLACK_WEBHOOK_BODY_BYTES + 1),
      headers: { 'content-type': 'application/json' },
      method: 'POST'
    })
    expect(oversized.status).toBe(413)
  })
})

function createTestBot() {
  const logs: Array<{ data?: unknown; level: string; message: string }> = []
  const logger: Logger = {
    debug: (message, data) => { logs.push({ data, level: 'debug', message }) },
    info: (message, data) => { logs.push({ data, level: 'info', message }) },
    warn: (message, data) => { logs.push({ data, level: 'warn', message }) },
    error: (message, data) => { logs.push({ data, level: 'error', message }) },
    child: () => logger
  }
  const bot = createSlackbotV2({
    apiUrl: 'http://api.test',
    botToken: 'xoxb-test',
    logger,
    recoverRenderObligationsOnStart: false,
    signingSecret: 'secret',
    state: createMemoryState()
  })
  return { bot, logs }
}

function signSlackBody(secret: string, timestamp: string, rawBody: string): string {
  return `v0=${createHmac('sha256', secret).update(`v0:${timestamp}:${rawBody}`).digest('hex')}`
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
