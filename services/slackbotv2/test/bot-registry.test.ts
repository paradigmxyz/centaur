import { describe, expect, test } from 'bun:test'
import { Hono } from 'hono'
import { createBotRegistry, type ActiveSlackBotConfig } from '../src/bot-registry'
import { sessionThreadKey } from '../src/session-api'
import type { SlackbotV2, SlackbotV2Options } from '../src/types'

function stubBaseOptions(bots: () => ActiveSlackBotConfig[]): SlackbotV2Options {
  return {
    apiUrl: 'http://api-rs.test',
    apiKey: 'test-key',
    botToken: 'xoxb-default',
    botUserId: 'UDEFAULT',
    signingSecret: 'default-secret',
    fetch: async input => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === 'http://api-rs.test/api/slack/bots') {
        return new Response(JSON.stringify({ bots: bots() }), {
          status: 200,
          headers: { 'content-type': 'application/json' }
        })
      }
      return new Response('not found', { status: 404 })
    }
  }
}

describe('sessionThreadKey', () => {
  test('leaves default bot thread keys unchanged', () => {
    expect(sessionThreadKey({}, 'slack:C123:1700.1')).toBe('slack:C123:1700.1')
  })

  test('namespaces named bot thread keys under slack:bot:<slug>', () => {
    expect(sessionThreadKey({ botSlug: 'ea' }, 'slack:C123:1700.1')).toBe('slack:bot:ea:C123:1700.1')
    expect(sessionThreadKey({ botSlug: 'ea' }, 'slack:T1:C123:1700.1')).toBe(
      'slack:bot:ea:T1:C123:1700.1'
    )
  })
})

describe('createBotRegistry', () => {
  test('registers bots, routes webhooks by slug, and removes disabled bots on refresh', async () => {
    let activeBots: ActiveSlackBotConfig[] = [
      {
        id: 'bot_1',
        slug: 'ea',
        name: 'EA',
        bot_token: 'xoxb-ea',
        signing_secret: 'sec-ea',
        bot_user_id: 'UEABOT',
        app_id: 'AEABOT',
        principal_id: 'prn_1',
        principal_foreign_id: 'bot-ea'
      }
    ]
    const created: SlackbotV2Options[] = []
    const registry = createBotRegistry({
      baseOptions: stubBaseOptions(() => activeBots),
      createBot: opts => {
        created.push(opts)
        const app = new Hono()
        app.post('/api/webhooks/slack', async c => {
          const body = await c.req.text()
          return c.json({ slug: opts.botSlug, body })
        })
        return { app, chat: {} as SlackbotV2['chat'], drain: async () => 0 }
      }
    })

    const res = await registry.handleWebhook(
      'ea',
      new Request('http://localhost/api/webhooks/slack/bots/ea', {
        method: 'POST',
        body: '{"ok":true}'
      })
    )
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({ slug: 'ea', body: '{"ok":true}' })
    expect(created).toHaveLength(1)
    expect(created[0]?.defaultHarnessType).toBe('nanocode')
    expect(created[0]?.enabledHarnesses).toEqual(['nanocode'])
    expect(created[0]?.stateKeyPrefix).toBe('slackbotv2:bot:ea')

    // Unchanged refresh does not recreate the bot
    await registry.refresh()
    expect(created).toHaveLength(1)

    // Removing the bot makes subsequent webhooks 404
    activeBots = []
    await registry.refresh()
    const missing = await registry.handleWebhook(
      'ea',
      new Request('http://localhost/api/webhooks/slack/bots/ea', { method: 'POST' })
    )
    expect(missing.status).toBe(404)
  })

  test('inherits thread-level proactivity without channel rules', async () => {
    const activeBots: ActiveSlackBotConfig[] = [
      {
        id: 'bot_1',
        slug: 'ea',
        name: 'EA',
        bot_token: 'xoxb-ea',
        signing_secret: 'sec-ea',
        bot_user_id: 'UEABOT',
        app_id: 'AEABOT',
        principal_id: 'prn_1',
        principal_foreign_id: 'bot-ea'
      }
    ]
    const classifier = async () => ({ respond: true })
    const created: SlackbotV2Options[] = []
    const registry = createBotRegistry({
      baseOptions: {
        ...stubBaseOptions(() => activeBots),
        proactivity: {
          classifier,
          debounceMs: 1_500,
          policy: 'single_player',
          rules: {
            default: [{ name: 'triage', when: 'someone reports an outage' }],
            channels: { C123: [{ name: 'alerts', when: 'alert fires' }] }
          },
          timeoutMs: 2_500
        }
      },
      createBot: opts => {
        created.push(opts)
        return { app: new Hono(), chat: {} as SlackbotV2['chat'], drain: async () => 0 }
      }
    })

    await registry.refresh()
    expect(created).toHaveLength(1)
    expect(created[0]?.proactivity).toEqual({
      classifier,
      debounceMs: 1_500,
      policy: 'single_player',
      rules: undefined,
      timeoutMs: 2_500
    })
  })
})
