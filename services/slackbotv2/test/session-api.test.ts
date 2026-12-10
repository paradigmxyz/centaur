import { describe, expect, test } from 'bun:test'
import {
  clearConversationNameCacheForTests,
  clearRequesterIdentityCacheForTests,
  DEFAULT_SESSION_IDLE_TIMEOUT_MS,
  forwardToSessionApi,
  harnessRestartPreamble,
  interruptSessionExecution,
  isSessionPrincipalAdmissionDenied,
  isSlackFileUrl,
  NON_SLACK_FILE_URL_ERROR,
  openSessionEventStream,
  resolveSlackHomeTeamId,
  SessionApiError,
  serializeAttachment,
  serializeMessage
} from '../src/session-api'
import { generativeUiTurnNote } from '../src/generative-ui'
import { renderSlackDisplayText } from '../src/slack-display-text'
import type {
  ForwardSessionInput,
  JsonObject,
  JsonValue,
  SlackbotV2ApiMessage,
  SlackbotV2Options
} from '../src/types'

type RecordedRequest = {
  body: unknown
  url: string
}

describe('session admission errors', () => {
  test('recognizes only the typed preapproval denial', () => {
    const error = new SessionApiError({
      action: 'create session',
      body: JSON.stringify({ code: 'session_principal_not_preapproved' }),
      retryable: false,
      status: 403,
      statusText: 'Forbidden'
    })

    expect(isSessionPrincipalAdmissionDenied(error)).toBe(true)
    expect(isSessionPrincipalAdmissionDenied(new Error('forbidden'))).toBe(false)
  })
})

function apiMessage(
  text: string,
  overrides: Partial<SlackbotV2ApiMessage> = {}
): SlackbotV2ApiMessage {
  const raw = overrides.raw ?? {}
  const displayText = renderSlackDisplayText({ raw, text })
  return {
    attachments: [],
    author: {
      fullName: 'Test User',
      isBot: false,
      isMe: false,
      userId: 'U1',
      userName: 'test'
    },
    displayText: displayText.text,
    displayTextSource: displayText.source,
    id: '1700000000.000100',
    isMention: true,
    raw,
    rawSlackAttachmentCount: displayText.rawAttachmentCount,
    rawSlackBlockCount: displayText.rawBlockCount,
    teamId: 'T1',
    text,
    threadId: 'slack:C1:1700000000.000100',
    timestamp: '2026-06-10T00:00:00.000Z',
    ...overrides
  }
}

function forwardInput(
  message: SlackbotV2ApiMessage,
  overrides: Partial<ForwardSessionInput> = {}
): ForwardSessionInput {
  return {
    afterEventId: 0,
    executeMessage: message,
    messages: [message],
    onEventId: () => undefined,
    openStream: false,
    threadId: message.threadId,
    ...overrides
  }
}

function fakeApi(responses: { createSession?: Array<{ body?: unknown; status: number }> } = {}) {
  const requests: RecordedRequest[] = []
  const createResponses = [...(responses.createSession ?? [])]
  const fetchFn = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const url = String(input)
    const body = init?.body ? JSON.parse(String(init.body)) : undefined
    requests.push({ body, url })
    if (url.endsWith('/execute')) {
      return Response.json({
        execution_id: 'exec-1',
        ok: true,
        status: 'running',
        thread_key: 'slack:C1:1700000000.000100'
      })
    }
    if (url.endsWith('/interrupt')) {
      return Response.json({
        execution_id: 'exec-1',
        interrupted: true,
        ok: true,
        thread_key: 'slack:C1:1700000000.000100'
      })
    }
    if (!url.endsWith('/messages') && createResponses.length > 0) {
      const next = createResponses.shift()!
      return Response.json(next.body ?? { ok: next.status < 400 }, { status: next.status })
    }
    return Response.json({ ok: true })
  }
  return { fetchFn, requests }
}

function options(fetchFn: SlackbotV2Options['fetch']): SlackbotV2Options {
  return {
    apiUrl: 'http://api.test',
    botToken: 'xoxb-test',
    fetch: fetchFn,
    signingSecret: 'secret'
  }
}

function executeBody(requests: RecordedRequest[]): Record<string, unknown> {
  const execute = requests.find(request => request.url.endsWith('/execute'))
  return (execute?.body ?? {}) as Record<string, unknown>
}

function executeLine(requests: RecordedRequest[]): JsonObject {
  const inputLines = (executeBody(requests) as { input_lines: string[] }).input_lines
  return JSON.parse(inputLines[0]!) as JsonObject
}

function appendedTextParts(requests: RecordedRequest[]): string[] {
  const append = requests.find(request => request.url.endsWith('/messages'))
  const messages = ((append?.body as { messages?: Array<{ parts?: JsonValue[] }> }).messages ?? [])
  return messages.flatMap(message =>
    (message.parts ?? []).flatMap(part =>
      isJsonRecord(part) && part.type === 'text' && typeof part.text === 'string'
        ? [part.text]
        : []
    )
  )
}

function lineContent(line: JsonObject): JsonObject[] {
  const message = line.message
  if (!isJsonRecord(message)) return []
  return Array.isArray(message.content) ? message.content.filter(isJsonRecord) : []
}

function textPartIncludes(part: JsonObject, text: string): boolean {
  return typeof part.text === 'string' && part.text.includes(text)
}

function isJsonRecord(value: JsonValue | undefined): value is JsonObject {
  return Boolean(value && typeof value === 'object' && !Array.isArray(value))
}

describe('Slack home team resolution', () => {
  test('resolves the home team ID from auth.test', async () => {
    const realFetch = globalThis.fetch
    let request: Request | undefined
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      request = new Request(input, init)
      return Response.json({ ok: true, team_id: 'T_HOME' })
    }) as typeof fetch
    try {
      const teamId = await resolveSlackHomeTeamId({
        apiUrl: 'http://api.test',
        botToken: 'xoxb-test',
        signingSecret: 'secret',
        slackApiUrl: 'https://slack.test/api/'
      })

      expect(teamId).toBe('T_HOME')
      expect(request?.url).toBe('https://slack.test/api/auth.test')
      expect(request?.method).toBe('GET')
      expect(request?.headers.get('authorization')).toBe('Bearer xoxb-test')
    } finally {
      globalThis.fetch = realFetch
    }
  })

  test('rejects startup when auth.test cannot resolve a home team ID', async () => {
    const realFetch = globalThis.fetch
    globalThis.fetch = (async (_input: RequestInfo | URL, _init?: RequestInit) =>
      Response.json({ error: 'invalid_auth', ok: false }, { status: 401 })) as typeof fetch
    try {
      await expect(
        resolveSlackHomeTeamId({
          apiUrl: 'http://api.test',
          botToken: 'xoxb-test',
          signingSecret: 'secret',
          slackApiUrl: 'https://slack.test/api/'
        })
      ).rejects.toThrow('Slack auth.test failed to resolve the bot home team ID')
    } finally {
      globalThis.fetch = realFetch
    }
  })
})

describe('Slack home team API metadata', () => {
  test('exposes the home team ID throughout durable session requests', async () => {
    const { fetchFn, requests } = fakeApi()

    await forwardToSessionApi(
      { ...options(fetchFn), slackHomeTeamId: 'T_HOME' },
      forwardInput(apiMessage('hello'))
    )

    const create = requests.find(request => request.url.endsWith('.000100'))?.body as {
      metadata?: JsonObject
    }
    const append = requests.find(request => request.url.endsWith('/messages'))?.body as {
      messages?: Array<{ metadata?: JsonObject }>
    }
    const execute = executeBody(requests) as { metadata?: JsonObject }

    expect(create.metadata?.slack_home_team_id).toBe('T_HOME')
    expect(append.messages?.[0]?.metadata?.slack_home_team_id).toBe('T_HOME')
    expect(execute.metadata?.slack_home_team_id).toBe('T_HOME')
    expect(executeLine(requests).trace_metadata).toEqual(
      expect.objectContaining({ slack_home_team_id: 'T_HOME' })
    )
  })

  test('omits the home team ID when it is unavailable', async () => {
    const { fetchFn, requests } = fakeApi()

    await forwardToSessionApi(options(fetchFn), forwardInput(apiMessage('hello')))

    const create = requests.find(request => request.url.endsWith('.000100'))?.body as {
      metadata?: JsonObject
    }
    const execute = executeBody(requests) as { metadata?: JsonObject }

    expect(create.metadata?.slack_home_team_id).toBeUndefined()
    expect(execute.metadata?.slack_home_team_id).toBeUndefined()
  })
})

describe('session event streaming', () => {
  test('passes activity summary and steering events through to the renderer source stream', async () => {
    const encoded = new TextEncoder().encode(
      [
        'id: 1',
        'event: session.activity_summary',
        'data: {"summary":"The agent is reading App Server events."}',
        '',
        'id: 2',
        'event: session.steering_delivered',
        'data: {"execution_id":"exec-1","input_line_count":1}',
        '',
        'id: 3',
        'event: session.execution_completed',
        'data: {"result_text":"done"}',
        '',
      ].join('\n')
    )
    const fetchFn: SlackbotV2Options['fetch'] = async () =>
      new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(encoded)
            controller.close()
          }
        }),
        { headers: { 'content-type': 'text/event-stream' } }
      )
    const seenEventIds: number[] = []

    const stream = await openSessionEventStream(options(fetchFn), {
      afterEventId: 0,
      executionId: 'exec-1',
      onEventId: eventId => seenEventIds.push(eventId),
      threadId: 'slack:C1:1700000000.000100'
    })
    const events = []
    for await (const event of stream) events.push(event)

    expect(events[0]).toEqual({
      data: { summary: 'The agent is reading App Server events.' },
      event: 'session.activity_summary',
      eventId: 1,
      eventKind: 'session.activity_summary'
    })
    expect(events[1]).toEqual({
      data: { execution_id: 'exec-1', input_line_count: 1 },
      event: 'session.steering_delivered',
      eventId: 2,
      eventKind: 'session.steering_delivered'
    })
    expect(events[2]).toMatchObject({
      event: 'session.execution_completed',
      eventId: 3,
      eventKind: 'session.execution_completed'
    })
    expect(seenEventIds).toEqual([1, 2, 3])
  })

  test('passes cancelled executions through without interruption wording', async () => {
    const encoded = new TextEncoder().encode(
      [
        'id: 1',
        'event: session.execution_cancelled',
        'data: {"status":"cancelled","reason":"turn_interrupted"}',
        '',
      ].join('\n')
    )
    const fetchFn: SlackbotV2Options['fetch'] = async () =>
      new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(encoded)
            controller.close()
          }
        }),
        { headers: { 'content-type': 'text/event-stream' } }
      )
    const seenEventIds: number[] = []

    const stream = await openSessionEventStream(options(fetchFn), {
      afterEventId: 0,
      executionId: 'exec-1',
      onEventId: eventId => seenEventIds.push(eventId),
      threadId: 'slack:C1:1700000000.000100'
    })
    const events = []
    for await (const event of stream) events.push(event)

    expect(events).toEqual([
      {
        data: { status: 'cancelled', reason: 'turn_interrupted' },
        event: 'session.execution_cancelled',
        eventId: 1,
        eventKind: 'session.execution_cancelled'
      }
    ])
    expect(seenEventIds).toEqual([1])
  })
})

describe('session interruption', () => {
  test('posts interruption reason to the thread interrupt endpoint', async () => {
    const { fetchFn, requests } = fakeApi()

    const response = await interruptSessionExecution(
      options(fetchFn),
      'slack:C1:1700000000.000100',
      'Interrupted from Slack by U1'
    )

    expect(response.interrupted).toBe(true)
    const interrupt = requests.find(request => request.url.endsWith('/interrupt'))
    expect(interrupt?.url).toBe(
      'http://api.test/api/session/slack%3AC1%3A1700000000.000100/interrupt'
    )
    expect(interrupt?.body).toEqual({ reason: 'Interrupted from Slack by U1' })
  })
})

describe('Slack display text fallback', () => {
  test('serializeMessage extracts raw Slack blocks when adapter text is empty', async () => {
    const raw = {
      blocks: [
        {
          text: { text: '*Alert:* <https://example.test/incident|prod down>', type: 'mrkdwn' },
          type: 'section'
        },
        {
          elements: [{ text: 'prd-centaur-na', type: 'mrkdwn' }],
          type: 'context'
        }
      ],
      team_id: 'T1'
    }
    const message = await serializeMessage({
      attachments: [],
      author: {
        fullName: 'Test User',
        isBot: false,
        isMe: false,
        userId: 'U1',
        userName: 'test'
      },
      id: '1700000000.000100',
      isMention: true,
      metadata: { dateSent: new Date('2026-06-10T00:00:00.000Z') },
      raw,
      text: '',
      threadId: 'slack:C1:1700000000.000100'
    } as unknown as Parameters<typeof serializeMessage>[0])

    expect(message.displayTextSource).toBe('raw_blocks')
    expect(message.displayText).toBe(
      '*Alert:* prod down (https://example.test/incident)\nprd-centaur-na'
    )
    expect(message.rawSlackBlockCount).toBe(2)
  })

  test('forwards raw Slack block text to session parts and Codex input', async () => {
    const { fetchFn, requests } = fakeApi()
    const message = apiMessage('', {
      raw: {
        blocks: [
          {
            text: { text: '*Alert:* API errors above threshold', type: 'mrkdwn' },
            type: 'section'
          },
          {
            fields: [
              { text: '*service*\ncodex-app-server', type: 'mrkdwn' },
              { text: '*sandbox*\nprd-centaur-na', type: 'mrkdwn' }
            ],
            type: 'section'
          }
        ]
      }
    })

    await forwardToSessionApi(options(fetchFn), forwardInput(message))

    const expected = '*Alert:* API errors above threshold\n*service*\ncodex-app-server\n*sandbox*\nprd-centaur-na'
    expect(appendedTextParts(requests)).toContain(expected)

    const line = executeLine(requests)
    expect(line.trace_metadata).toEqual(
      expect.objectContaining({
        slack_display_text_chars: expected.length,
        slack_raw_block_count: 2,
        slack_text_source: 'raw_blocks'
      })
    )
    expect(lineContent(line).at(-1)).toEqual({ type: 'text', text: expected })
  })

  test('includes API-owned Slack upload destination in visible Codex input', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(options(fetchFn), forwardInput(apiMessage('make an image')))

    const context = lineContent(executeLine(requests)).find(part =>
      typeof part.text === 'string' && part.text.includes('# Slack Session Context')
    )
    expect(context?.text).toContain('session_context.slack.channel_id: C1')
    expect(context?.text).toContain('session_context.slack.thread_ts: 1700000000.000100')
    expect(context?.text).toContain('thread_key: slack:C1:1700000000.000100')
    expect(context?.text).toContain('tools.slack.upload_file({ channel: "C1", thread_ts: "1700000000.000100"')
    expect(context?.text).toContain('Do not recover this destination with Slack search.')
  })

  test('includes team id for team-qualified Slack thread keys', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(
      options(fetchFn),
      forwardInput(apiMessage('make an image', { threadId: 'slack:T1:C1:1700000000.000100' }))
    )

    const context = lineContent(executeLine(requests)).find(part =>
      typeof part.text === 'string' && part.text.includes('# Slack Session Context')
    )
    expect(context?.text).toContain('session_context.slack.team_id: T1')
    expect(context?.text).toContain('session_context.slack.channel_id: C1')
    expect(context?.text).toContain('session_context.slack.thread_ts: 1700000000.000100')
    expect(context?.text).toContain('thread_key: slack:T1:C1:1700000000.000100')
  })

  test('uses raw Slack block text in prior thread context instead of no text', async () => {
    const { fetchFn, requests } = fakeApi()
    const root = apiMessage('', {
      id: '1700000000.000001',
      isMention: false,
      raw: {
        blocks: [
          {
            text: { text: 'Incident: queue stalled in prd-centaur-na', type: 'mrkdwn' },
            type: 'section'
          }
        ]
      }
    })
    const current = apiMessage('investigate', { id: '1700000000.000002' })

    await forwardToSessionApi(
      options(fetchFn),
      forwardInput(current, {
        executeContextMessages: [root, current],
        messages: [root, current]
      })
    )

    const context = lineContent(executeLine(requests)).find(part =>
      typeof part.text === 'string' && part.text.includes('# Slack Thread Context')
    )
    expect(context?.text).toContain('Incident: queue stalled in prd-centaur-na')
    expect(context?.text).not.toContain('[no text]')
  })

  test('falls back to raw Slack attachment text when blocks are absent', async () => {
    const { fetchFn, requests } = fakeApi()
    const message = apiMessage('', {
      raw: {
        attachments: [
          {
            fallback: 'Monitor alert fired',
            fields: [
              { title: 'Service', value: 'centaur-api-rs' },
              { title: 'Cluster', value: 'prd-centaur-na' }
            ],
            title: 'High error rate'
          }
        ]
      }
    })

    await forwardToSessionApi(options(fetchFn), forwardInput(message))

    const expected = 'Monitor alert fired\nHigh error rate\nService\ncentaur-api-rs\nCluster\nprd-centaur-na'
    expect(appendedTextParts(requests)).toContain(expected)
    const line = executeLine(requests)
    expect(line.trace_metadata).toEqual(
      expect.objectContaining({
        slack_raw_attachment_count: 1,
        slack_text_source: 'raw_attachments'
      })
    )
    expect(lineContent(line).at(-1)).toEqual({ type: 'text', text: expected })
  })

  test('forwards hidden Slack message links with non-empty adapter text', async () => {
    const { fetchFn, requests } = fakeApi()
    const slackUrl = 'https://acme.slack.com/archives/C1234567890/p1700000000000100'
    const serialized = await serializeMessage({
      attachments: [],
      author: {
        fullName: 'Test User',
        isBot: false,
        isMe: false,
        userId: 'U1',
        userName: 'test'
      },
      id: '1700000000.000100',
      isMention: true,
      links: [],
      metadata: { dateSent: new Date('2026-06-10T00:00:00.000Z') },
      raw: {
        blocks: [
          {
            elements: [
              {
                elements: [
                  { text: 'continue', type: 'text' },
                  { text: 'source thread', type: 'link', url: slackUrl }
                ],
                type: 'rich_text_section'
              }
            ],
            type: 'rich_text'
          }
        ],
        team_id: 'T1'
      },
      text: 'continue',
      threadId: 'slack:C1:1700000000.000100'
    } as unknown as Parameters<typeof serializeMessage>[0])

    await forwardToSessionApi(options(fetchFn), forwardInput(serialized))

    expect(serialized.links).toEqual([{ isSlackMessage: true, url: slackUrl }])
    const expected = [
      'continue',
      '',
      'Links included in the Slack message:',
      'If the request is context-dependent, inspect linked Slack message/thread links before responding.',
      `- Slack message/thread: ${slackUrl}`
    ].join('\n')
    expect(appendedTextParts(requests)).toContain(expected)

    const line = executeLine(requests)
    expect(line.trace_metadata).toEqual(
      expect.objectContaining({
        slack_link_count: 1,
        slack_text_source: 'text'
      })
    )
    expect(lineContent(line).at(-1)).toEqual({ type: 'text', text: expected })
  })

  test('does not duplicate links already visible in Slack text', async () => {
    const { fetchFn, requests } = fakeApi()
    const slackUrl = 'https://acme.slack.com/archives/C1234567890/p1700000000000100'
    const message = apiMessage(`continue (${slackUrl})`, {
      links: [{ isSlackMessage: true, url: slackUrl }]
    })

    await forwardToSessionApi(options(fetchFn), forwardInput(message))

    expect(appendedTextParts(requests)).toContain(`continue (${slackUrl})`)
    expect(appendedTextParts(requests).join('\n')).not.toContain('Links included in the Slack message')
  })
})

describe('Slack attachment serialization', () => {
  test('records timeout errors when attachment fetchData hangs', async () => {
    const fetchFn = (async () => Response.json({ ok: true })) as SlackbotV2Options['fetch']
    const startedAt = Date.now()
    const attachment = await serializeAttachment(
      {
        fetchData: () => new Promise<Buffer>(() => undefined),
        name: 'hung.txt',
        type: 'file'
      } as Parameters<typeof serializeAttachment>[0],
      { ...options(fetchFn), slackApiTimeoutMs: 25 }
    )

    expect(Date.now() - startedAt).toBeLessThan(500)
    expect(attachment.fetchError).toBe('fetch Slack attachment timed out after 25ms')
  })

  test('trusts only Slack file origins', () => {
    for (const url of [
      'https://files.slack.com/files-pri/T1-F1/download/a.png',
      'https://files.slack-gov.com/files-pri/T1-F1/a.png'
    ]) {
      expect(isSlackFileUrl(url), url).toBe(true)
    }
    for (const url of [
      'https://slack.com/api/auth.test',
      'https://slack.com/files/a.png',
      'http://slack.test/files/a.png',
      'https://files.example/a.png',
      'https://files.slack.com.example/a.png',
      'https://files.slack.com@files.example/a.png',
      'http://files.slack.com/a.png',
      'not a url'
    ]) {
      expect(isSlackFileUrl(url), url).toBe(false)
    }
  })

  test('sends the bot token only to Slack-hosted raw event files', async () => {
    const requests: { authorization: string | null; url: string }[] = []
    const fetchFn = (async (input, init) => {
      requests.push({
        authorization: new Headers(init?.headers).get('authorization'),
        url: String(input)
      })
      return new Response('file-bytes')
    }) as SlackbotV2Options['fetch']
    const slackFileUrl = 'https://files.slack.com/files-pri/T1-F1/download/slack.png'

    const message = await serializeMessage(
      {
        attachments: [],
        author: {
          fullName: 'Test User',
          isBot: false,
          isMe: false,
          userId: 'U1',
          userName: 'test'
        },
        id: '1700000000.000100',
        isMention: true,
        links: [],
        metadata: { dateSent: new Date('2026-06-10T00:00:00.000Z') },
        raw: {
          files: [
            { id: 'F1', mimetype: 'image/png', name: 'slack.png', url_private_download: slackFileUrl },
            {
              id: 'F2',
              mimetype: 'image/png',
              name: 'elsewhere.png',
              url_private_download: 'https://files.example/elsewhere.png'
            }
          ],
          team_id: 'T1',
          text: 'see attached'
        },
        text: 'see attached',
        threadId: 'slack:C1:1700000000.000100'
      } as unknown as Parameters<typeof serializeMessage>[0],
      options(fetchFn)
    )

    expect(requests).toEqual([{ authorization: 'Bearer xoxb-test', url: slackFileUrl }])
    expect(message.attachments).toEqual([
      expect.objectContaining({
        dataBase64: Buffer.from('file-bytes').toString('base64'),
        name: 'slack.png'
      }),
      expect.objectContaining({ fetchError: NON_SLACK_FILE_URL_ERROR, name: 'elsewhere.png' })
    ])
    expect(message.attachments[1]).not.toHaveProperty('dataBase64')
  })
})

describe('forwardToSessionApi generative UI note', () => {
  const cardNotes = (requests: RecordedRequest[]) =>
    lineContent(executeLine(requests)).filter(part =>
      textPartIncludes(part, '# Slack card (generative UI)')
    )

  test('puts the note right before the user text when the turn carries one', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(
      { ...options(fetchFn), generativeUi: { enabled: true, limits: { tables: 1, charts: 2 } } },
      forwardInput(apiMessage('summarize the close'), {
        generativeUiNote: generativeUiTurnNote({ tables: 1, charts: 2 })
      })
    )
    const notes = cardNotes(requests)
    expect(notes).toHaveLength(1)
    const text = String(notes[0]!.text)
    expect(text).toContain('tagged json-render')
    expect(text).toContain('- Table:')
    expect(text).toContain('tables: 1, charts: 2')
    const content = lineContent(executeLine(requests))
    const noteIndex = content.findIndex(part => textPartIncludes(part, '# Slack card (generative UI)'))
    expect(noteIndex).toBe(content.length - 2)
    expect(textPartIncludes(content[content.length - 1]!, 'summarize the close')).toBe(true)
  })

  test('sends no note when the turn does not carry one, even with the flag on', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(
      { ...options(fetchFn), generativeUi: { enabled: true } },
      forwardInput(apiMessage('summarize the close'))
    )
    expect(cardNotes(requests)).toHaveLength(0)
  })
})

describe('forwardToSessionApi overrides', () => {
  test('includes provider override on the execute input line', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(
      options(fetchFn),
      forwardInput(apiMessage('review this'), {
        model: 'custom-model',
        provider: 'responses'
      })
    )
    const execute = requests.find(request => request.url.endsWith('/execute'))
    const line = JSON.parse((execute?.body as { input_lines: string[] }).input_lines[0]!)
    expect(line.model).toBe('custom-model')
    expect(line.provider).toBe('responses')
  })

  test('omits provider field when no override is set', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(options(fetchFn), forwardInput(apiMessage('hi')))
    const execute = requests.find(request => request.url.endsWith('/execute'))
    const line = JSON.parse((execute?.body as { input_lines: string[] }).input_lines[0]!)
    expect('provider' in line).toBe(false)
  })

  test('includes default idle timeout on execute requests', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(options(fetchFn), forwardInput(apiMessage('hi')))
    expect(executeBody(requests).idle_timeout_ms).toBe(DEFAULT_SESSION_IDLE_TIMEOUT_MS)
  })

  test('caps default idle timeout to max duration on execute requests', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(
      { ...options(fetchFn), maxDurationMs: 60_000 },
      forwardInput(apiMessage('hi'))
    )
    expect(executeBody(requests).idle_timeout_ms).toBe(60_000)
    expect(executeBody(requests).max_duration_ms).toBe(60_000)
  })

  test('allows idle timeout override on execute requests', async () => {
    const { fetchFn, requests } = fakeApi()
    await forwardToSessionApi(
      { ...options(fetchFn), idleTimeoutMs: 12_345 },
      forwardInput(apiMessage('hi'))
    )
    expect(executeBody(requests).idle_timeout_ms).toBe(12_345)
  })

  test('retries session creation with existing harness on 409 conflict', async () => {
    const { fetchFn, requests } = fakeApi({
      createSession: [
        {
          body: {
            code: 'harness_conflict',
            error:
              'session slack:C1:1700000000.000100 already exists with harness_type codex, requested claudecode',
            existing_harness: 'codex',
            ok: false,
            requested_harness: 'claudecode'
          },
          status: 409
        },
        { status: 200 }
      ]
    })
    await forwardToSessionApi(
      options(fetchFn),
      forwardInput(apiMessage('review this'), { harnessType: 'claudecode' })
    )
    const creates = requests.filter(request => request.url.endsWith('.000100'))
    expect(creates.map(request => (request.body as { harness_type: string }).harness_type)).toEqual(
      ['claudecode', 'codex']
    )
    expect(requests.some(request => request.url.endsWith('/execute'))).toBe(true)
  })

  test('recovers existing harness from the error message when fields are absent', async () => {
    const { fetchFn, requests } = fakeApi({
      createSession: [
        {
          body: {
            error:
              'session slack:C1:1700000000.000100 already exists with harness_type amp, requested codex',
            ok: false
          },
          status: 409
        },
        { status: 200 }
      ]
    })
    await forwardToSessionApi(options(fetchFn), forwardInput(apiMessage('hi')))
    const creates = requests.filter(request => request.url.endsWith('.000100'))
    expect(creates.map(request => request.body)).toEqual([
      expect.objectContaining({ default_harness_type: 'codex' }),
      expect.objectContaining({ harness_type: 'amp' })
    ])
  })

  test('restarts an existing disabled harness instead of routing back to it on conflict', async () => {
    const { fetchFn, requests } = fakeApi({
      createSession: [
        {
          body: {
            error: 'session slack:C1:1700000000.000100 already exists with harness_type amp, requested codex',
            ok: false
          },
          status: 409
        },
        { status: 200 }
      ]
    })
    await forwardToSessionApi(
      { ...options(fetchFn), enabledHarnesses: ['codex', 'claudecode'] },
      forwardInput(apiMessage('hi'))
    )
    const creates = requests.filter(request => request.url.endsWith('.000100'))
    expect(creates.map(request => request.body)).toEqual([
      expect.objectContaining({ default_harness_type: 'codex' }),
      expect.objectContaining({ harness_type: 'codex', on_harness_conflict: 'restart' })
    ])
    expect(requests.some(request => request.url.endsWith('/execute'))).toBe(true)
  })

  test('rejects disabled harnesses before making any session API requests', async () => {
    const { fetchFn, requests } = fakeApi()
    await expect(forwardToSessionApi(
      { ...options(fetchFn), enabledHarnesses: ['codex'] },
      forwardInput(apiMessage('hi'), { harnessType: 'amp' })
    )).rejects.toThrow('Harness amp is not enabled for this deployment')
    expect(requests).toEqual([])
  })

  test('does not execute when the API resolves a disabled harness', async () => {
    const { fetchFn, requests } = fakeApi({
      createSession: [{ status: 200, body: { harness_type: 'amp' } }]
    })
    await expect(forwardToSessionApi(
      { ...options(fetchFn), enabledHarnesses: ['codex'] },
      forwardInput(apiMessage('hi'))
    )).rejects.toThrow('Harness amp is not enabled for this deployment')
    expect(requests.some(request => request.url.endsWith('/execute'))).toBe(false)
  })

  test('surfaces non-conflict create failures', async () => {
    const { fetchFn } = fakeApi({
      createSession: [{ body: { error: 'boom', ok: false }, status: 500 }]
    })
    await expect(
      forwardToSessionApi(options(fetchFn), forwardInput(apiMessage('hi')))
    ).rejects.toThrow('create session failed: 500')
  })

  test('times out when session creation never settles', async () => {
    const fetchFn = (() => new Promise<Response>(() => undefined)) as SlackbotV2Options['fetch']
    await expect(
      forwardToSessionApi(
        { ...options(fetchFn), sessionApiTimeoutMs: 25 },
        forwardInput(apiMessage('hi'))
      )
    ).rejects.toThrow('create session timed out after 25ms')
  })
})

describe('forwardToSessionApi harness restart', () => {
  test('harness_switched response fires onSessionRestarted and prepends the preamble', async () => {
    const { fetchFn, requests } = fakeApi({
      createSession: [{ body: { ok: true, harness_switched: true }, status: 200 }]
    })
    const message = apiMessage('continue with codex')
    const input = forwardInput(message, { harnessType: 'codex' })
    let restarted = false
    await forwardToSessionApi(options(fetchFn), input, {
      onSessionRestarted: async () => {
        restarted = true
        input.contextPreamble = harnessRestartPreamble(
          [
            { ...message, id: '1700000000.000001', text: 'earlier question' },
            {
              ...message,
              author: { ...message.author, isMe: true, userName: 'centaur' },
              id: '1700000000.000002',
              text: 'earlier answer'
            },
            message
          ],
          message.id
        )
      }
    })
    expect(restarted).toBe(true)
    const execute = requests.find(request => request.url.endsWith('/execute'))
    const line = JSON.parse((execute?.body as { input_lines: string[] }).input_lines[0]!)
    const content = lineContent(line)
    const requesterContext = content.find(part => textPartIncludes(part, '# Requester Context'))
    const preamble = content.find(part =>
      textPartIncludes(part, 'restarted on a different agent harness')
    )
    const current = content.at(-1)
    expect(requesterContext?.type).toBe('text')
    expect(requesterContext?.text).toContain('# Requester Context')
    expect(requesterContext?.text).not.toContain('restarted on a different agent harness')
    expect(preamble?.type).toBe('text')
    expect(preamble?.text).toContain('restarted on a different agent harness')
    expect(preamble?.text).toContain('[test]: earlier question')
    expect(preamble?.text).toContain('[assistant]: earlier answer')
    expect(preamble?.text).not.toContain('continue with codex')
    expect(current).toEqual({ type: 'text', text: 'continue with codex' })
  })

  test('no restart leaves the execute line without a preamble', async () => {
    const { fetchFn, requests } = fakeApi()
    const input = forwardInput(apiMessage('plain message'), { harnessType: 'codex' })
    let restarted = false
    await forwardToSessionApi(options(fetchFn), input, {
      onSessionRestarted: async () => {
        restarted = true
      }
    })
    expect(restarted).toBe(false)
    const execute = requests.find(request => request.url.endsWith('/execute'))
    const line = JSON.parse((execute?.body as { input_lines: string[] }).input_lines[0]!)
    const requesterContext = lineContent(line).find(part =>
      textPartIncludes(part, '# Requester Context')
    )
    expect(requesterContext?.text).toContain('# Requester Context')
    expect(requesterContext?.text).not.toContain('restarted on a different agent harness')
    expect(line.message.content.at(-1)).toEqual({ type: 'text', text: 'plain message' })
  })
})

describe('harnessRestartPreamble', () => {
  const base = apiMessage('current')

  test('returns undefined when there is no prior history', () => {
    expect(harnessRestartPreamble([base], base.id)).toBeUndefined()
  })

  test('truncates very long transcripts from the front', () => {
    const history = [
      { ...base, id: 'old.1', text: 'x'.repeat(30_000) },
      { ...base, id: 'old.2', text: 'most recent line' },
      base
    ]
    const preamble = harnessRestartPreamble(history, base.id)!
    expect(preamble).toContain('…(earlier messages truncated)')
    expect(preamble).toContain('most recent line')
    expect(preamble.length).toBeLessThan(26_000)
  })
})

describe('session principal display name', () => {
  function slackOptions(fetchFn: SlackbotV2Options['fetch']): SlackbotV2Options {
    return {
      apiUrl: 'http://api.test',
      botToken: 'xoxb-test',
      fetch: fetchFn,
      signingSecret: 'secret',
      // A slackApiUrl is required for the bot to make real Slack API calls
      // (channel/profile lookups); without it those lookups are skipped.
      slackApiUrl: 'http://slack.test/api/'
    }
  }

	  function createBody(requests: RecordedRequest[]): {
	    metadata?: {
	      slack_channel_id?: string
	      slack_conversation_name?: string
	      slack_team_id?: string
	      slack_user_email?: string
      slack_user_id?: string
    }
	  } {
	    return (requests.find(request => request.url.endsWith('.000100'))?.body ?? {}) as {
	      metadata?: {
	        slack_channel_id?: string
	        slack_conversation_name?: string
	        slack_team_id?: string
	        slack_user_email?: string
        slack_user_id?: string
      }
    }
  }

  // slackApiGet uses the global fetch (not options.fetch), so Slack lookups are
  // stubbed by swapping globalThis.fetch for the duration of the run; the
  // session API itself still goes through the injected options.fetch.
  async function withSlackStub(
    stub: (url: string) => Promise<Response> | Response,
    run: () => Promise<void>
  ): Promise<void> {
    const realFetch = globalThis.fetch
    globalThis.fetch = (async (input: RequestInfo | URL) =>
      stub(String(input))) as typeof fetch
    clearConversationNameCacheForTests()
    clearRequesterIdentityCacheForTests()
    try {
      await run()
    } finally {
      globalThis.fetch = realFetch
    }
  }

  test('continues creating the session when the channel lookup never settles', async () => {
    const { fetchFn, requests } = fakeApi()
    let slackCalls = 0
    await withSlackStub(
      url => {
        if (url.includes('conversations.info')) {
          slackCalls += 1
          return new Promise<Response>(() => undefined)
        }
        return Response.json({ ok: true })
      },
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(fetchFn), slackApiTimeoutMs: 25 },
          forwardInput(apiMessage('hi'))
        )
      }
    )
    expect(slackCalls).toBe(1)
    expect('slack_conversation_name' in (createBody(requests).metadata ?? {})).toBe(false)
    expect(requests.some(request => request.url.endsWith('/execute'))).toBe(true)
  })

  test('DM metadata falls back to the event team when the profile lookup fails', async () => {
    const { fetchFn, requests } = fakeApi()
    const dm = apiMessage('hi')
    dm.threadId = 'slack:D9:1700000000.000100'
    dm.raw = { channel: 'D9', team: 'THOST' }
    dm.teamId = 'THOST'
    await withSlackStub(
      () => Response.json({ error: 'user_not_found', ok: false }),
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(fetchFn), slackHomeTeamId: 'THOST' },
          forwardInput(dm)
        )
      }
    )
    expect(createBody(requests).metadata?.slack_team_id).toBe('THOST')
  })

  test('DM metadata drops an unverified foreign event team when the profile lookup fails', async () => {
    const { fetchFn, requests } = fakeApi()
    const dm = apiMessage('hi')
    dm.threadId = 'slack:D9:1700000000.000100'
    dm.raw = { channel: 'D9', team: 'TEXTERNAL' }
    dm.teamId = 'TEXTERNAL'
    await withSlackStub(
      () => Response.json({ error: 'user_not_found', ok: false }),
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(fetchFn), slackHomeTeamId: 'THOST' },
          forwardInput(dm)
        )
      }
    )
    expect(createBody(requests).metadata?.slack_team_id).toBeUndefined()
    expect(createBody(requests).metadata?.slack_user_id).toBe('U1')
  })

  test('DM metadata prefers the users.info home team over the event team', async () => {
    const { fetchFn, requests } = fakeApi()
    const dm = apiMessage('hi')
    dm.threadId = 'slack:D9:1700000000.000100'
    dm.raw = { channel: 'D9', team: 'THOST' }
    dm.teamId = 'THOST'
    await withSlackStub(
      url => {
        if (url.includes('users.info')) {
          return Response.json({
            ok: true,
            user: {
              id: 'U1',
              is_stranger: true,
              profile: { display_name: 'Grace Hopper' },
              team_id: 'TEXTERNAL'
            }
          })
        }
        return Response.json({ ok: true, profile: { display_name: 'Grace Hopper' } })
      },
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(fetchFn), slackHomeTeamId: 'THOST' },
          forwardInput(dm)
        )
      }
    )
    expect(createBody(requests).metadata?.slack_team_id).toBe('TEXTERNAL')
  })

  test('uses the email from users.info when the custom profile lookup fails', async () => {
    const { fetchFn, requests } = fakeApi()
    await withSlackStub(
      url => {
        if (url.includes('users.profile.get')) throw new Error('profile unavailable')
        return Response.json({ ok: true, user: {
          id: 'U1', team_id: 'T1', profile: { email: 'actor@example.com' }
        } })
      },
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(fetchFn), slackHomeTeamId: 'T1' },
          forwardInput(apiMessage('hi', { threadId: 'slack:D9:1700000000.000100' }))
        )
      }
    )
    expect(createBody(requests).metadata?.slack_user_email).toBe('actor@example.com')
    const execute = requests.find(request => request.url.endsWith('/execute'))
    expect((execute?.body as { metadata: JsonObject }).metadata.slack_user_email).toBe('actor@example.com')
  })

  test.each([
    { deleted: true },
    { is_bot: true },
    { is_app_user: true },
    { is_stranger: true },
    { is_restricted: true },
    { is_ultra_restricted: true },
    { team_id: 'T2' },
    { id: 'U2' },
    { id: undefined },
    { profile: {} }
  ])('does not attest email for users.info override %j', async override => {
    const { fetchFn, requests } = fakeApi()
    await withSlackStub(
      url => url.includes('users.info')
        ? Response.json({ ok: true, user: {
            id: 'U1', team_id: 'T1', profile: { email: 'actor@example.com' }, ...override
          } })
        : Response.json({ ok: true, profile: {
            id: 'U1', team_id: 'T1', deleted: false, is_restricted: false, email: 'other@example.com'
          } }),
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(fetchFn), slackHomeTeamId: 'T1' },
          forwardInput(apiMessage('hi'))
        )
      }
    )
    expect(createBody(requests).metadata?.slack_user_email).toBeUndefined()
  })

  test('isolates a named bot’s email scope from the default bot’s cache', async () => {
    const named = fakeApi()
    const primary = fakeApi()
    let infoCalls = 0
    await withSlackStub(
      url => url.includes('users.info')
        ? Response.json({ ok: true, user: {
            id: 'U1', team_id: 'T1',
            profile: ++infoCalls === 1 ? {} : { email: 'actor@example.com' }
          } })
        : Response.json({ ok: true, profile: {} }),
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(named.fetchFn), slackHomeTeamId: 'T1', botSlug: 'named' },
          forwardInput(apiMessage('named', { threadId: 'slack:D9:1700000000.000100' }))
        )
        await forwardToSessionApi(
          { ...slackOptions(primary.fetchFn), slackHomeTeamId: 'T1' },
          forwardInput(apiMessage('default', { threadId: 'slack:D9:1700000000.000100' }))
        )
      }
    )
    expect(infoCalls).toBe(2)
    expect(createBody(named.requests).metadata?.slack_user_email).toBeUndefined()
    expect(createBody(primary.requests).metadata?.slack_user_email).toBe('actor@example.com')
  })

  test('retries users.info on the next turn after a transient failure', async () => {
    const first = fakeApi()
    const second = fakeApi()
    let failed = true
    let retries = 0
    await withSlackStub(
      url => {
        if (!url.includes('users.info')) return Response.json({ ok: true, profile: {} })
        if (failed) return new Response(null, { status: 503 })
        retries++
        return Response.json({ ok: true, user: {
          id: 'U1', team_id: 'T1', profile: { email: 'actor@example.com' }
        } })
      },
      async () => {
        await forwardToSessionApi(
          { ...slackOptions(first.fetchFn), slackHomeTeamId: 'T1' },
          forwardInput(apiMessage('first', { threadId: 'slack:D9:1700000000.000100' }))
        )
        failed = false
        await forwardToSessionApi(
          { ...slackOptions(second.fetchFn), slackHomeTeamId: 'T1' },
          forwardInput(apiMessage('second', { threadId: 'slack:D9:1700000000.000100' }))
        )
      }
    )
    expect(retries).toBe(1)
    expect(createBody(first.requests).metadata?.slack_user_email).toBeUndefined()
    expect(createBody(second.requests).metadata?.slack_user_email).toBe('actor@example.com')
  })

  test('refreshes Slack authorization evidence independently of the GitHub handle', async () => {
    const { fetchFn, requests } = fakeApi()
    const now = Date.now
    let elapsed = 0
    let infoCalls = 0
    let profileCalls = 0
    Date.now = () => now() + elapsed
    try {
      await withSlackStub(
        url => {
          if (url.includes('users.info')) {
            infoCalls++
            return Response.json({ ok: true, user: {
              id: 'U1', team_id: 'T1', deleted: elapsed > 0, profile: { email: 'actor@example.com' }
            } })
          }
          if (url.includes('users.profile.get')) profileCalls++
          return Response.json({ ok: true, profile: {
            fields: { X123: { label: 'GitHub', value: 'test-actor' } }
          } })
        },
        async () => {
          const options = { ...slackOptions(fetchFn), slackHomeTeamId: 'T1' }
          await forwardToSessionApi(options, forwardInput(apiMessage('first')))
          elapsed = 6 * 60 * 1000
          await forwardToSessionApi(options, forwardInput(apiMessage('second')))
        }
      )
    } finally {
      Date.now = now
    }
    const turns = requests.filter(request => request.url.endsWith('/execute'))
      .map(request => (request.body as { metadata: JsonObject }).metadata)
    expect(turns[0]?.slack_user_email).toBe('actor@example.com')
    expect(turns[1]?.slack_user_email).toBeUndefined()
    expect(turns[1]?.github_handle).toBe('@test-actor')
    expect(infoCalls).toBe(2)
    expect(profileCalls).toBe(1)
  })

  test('falls back to no name when the channel lookup fails', async () => {
    const { fetchFn, requests } = fakeApi()
    await withSlackStub(
      url =>
        url.includes('conversations.info')
          ? Response.json({ error: 'channel_not_found', ok: false })
          : Response.json({ ok: true }),
      async () => {
        await forwardToSessionApi(slackOptions(fetchFn), forwardInput(apiMessage('hi')))
      }
    )
    expect('slack_conversation_name' in (createBody(requests).metadata ?? {})).toBe(false)
  })
})
