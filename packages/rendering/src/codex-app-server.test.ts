import { describe, expect, it } from 'bun:test'
import {
  CodexAppServerRendererEventMapper,
  codexAppServerToChatSdkStream,
  codexAppServerToRendererEvents,
  isRetryableCodexErrorNotification
} from './codex-app-server'
import type { RendererEvent } from './types'

describe('CodexAppServerRendererEventMapper', () => {
  it.each([
    ['', ''],
    ['\n', ''],
    ['', '\n'],
    ['\n', '\n'],
    ['\n\n', ''],
    ['', '\n\n']
  ])('separates distinct answer items with a paragraph boundary (%j, %j)', (suffix, prefix) => {
    const mapper = new CodexAppServerRendererEventMapper({ preStreamGraceMs: 0 })
    const question = 'Does it stay chopped?\n- Stays chopped\n- Only during animation'
    const answer = 'Opened draft PR to fix overlapping digits.'
    const events = [
      ...mapper.process({ type: 'item.agentMessage.delta', itemId: 'question', delta: question + suffix }),
      // Token chunks within one item must still concatenate exactly.
      ...mapper.process({ type: 'item.agentMessage.delta', itemId: 'answer', delta: prefix + 'Opened draft' }),
      ...mapper.process({ type: 'item.agentMessage.delta', itemId: 'answer', delta: ' PR to fix overlapping digits.' }),
      ...mapper.process({ type: 'item.completed', item: { id: 'answer', type: 'agentMessage', text: prefix + answer } }),
      ...mapper.flush()
    ]
    const streamed = events.flatMap(event => event.type === 'renderer.message.delta' ? [event.delta] : []).join('')
    expect(streamed).toBe(question + '\n\n' + answer)
    expect(events.at(-1)).toMatchObject({ type: 'renderer.done', answerMarkdown: streamed })
  })

  it('maps final answer deltas to generic renderer message deltas after activity exists', () => {
    const mapper = new CodexAppServerRendererEventMapper()

    const commandEvents = mapper.process({
      type: 'item.started',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test' }
    })
    expect(commandEvents).toContainEqual({
      type: 'renderer.task.update',
      task: {
        id: 'cmd-1',
        title: '1. Command execution',
        status: 'in_progress',
        details: [
          {
            type: 'code',
            language: 'sh',
            text: 'pnpm test'
          }
        ],
        output: undefined
      },
      flush: true
    })

    expect(
      mapper.process({
        type: 'item.started',
        item: { id: 'msg-1', type: 'agentMessage', phase: 'final_answer' }
      })
    ).toEqual([])

    expect(
      mapper.process({
        type: 'item.agentMessage.delta',
        itemId: 'msg-1',
        delta: 'Done.'
      })
    ).toContainEqual({
      type: 'renderer.message.delta',
      delta: 'Done.',
      force: false,
      planPrefix: true
    })
  })

  it('suppresses commentary thinking blocks', () => {
    const mapper = new CodexAppServerRendererEventMapper()

    expect(mapper.process({
      type: 'item.started',
      item: { id: 'thinking-1', type: 'agentMessage', phase: 'commentary' }
    })).toEqual([])
    expect(mapper.process({
      type: 'item.agentMessage.delta',
      itemId: 'thinking-1',
      delta: 'Checking the runtime.'
    })).toEqual([])

    const events = mapper.process({
      type: 'item.completed',
      item: {
        id: 'thinking-1',
        type: 'agentMessage',
        phase: 'commentary',
        text: 'Checking the runtime.'
      }
    })

    expect(events.some(event => event.type === 'renderer.message.delta')).toBe(false)
    expect(events.some(event => event.type === 'renderer.task.update')).toBe(false)

    const next = mapper.process({
      type: 'item.started',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test' }
    })
    expect(next.find(event => event.type === 'renderer.task.update')).toMatchObject({
      task: { id: 'cmd-1', title: '1. Command execution', status: 'in_progress' }
    })
  })

  it('suppresses unphased progress messages and promotes only the terminal message', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const output: Array<ReturnType<typeof mapper.process>[number]> = []
    const process = (event: unknown) => output.push(...mapper.process(event))

    process({ type: 'item.started', item: { id: 'progress-1', type: 'agentMessage' } })
    process({
      type: 'item.agentMessage.delta',
      itemId: 'progress-1',
      delta: 'Let me inspect the linked thread.'
    })
    process({
      type: 'item.completed',
      item: { id: 'progress-1', type: 'agentMessage', text: 'Let me inspect the linked thread.' }
    })
    process({
      type: 'item.started',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'slack thread C123:123.456' }
    })
    process({
      type: 'item.completed',
      item: {
        id: 'cmd-1',
        type: 'commandExecution',
        command: 'slack thread C123:123.456',
        status: 'completed'
      }
    })
    process({ type: 'item.started', item: { id: 'final-1', type: 'agentMessage' } })
    process({ type: 'item.agentMessage.delta', itemId: 'final-1', delta: 'Investigation complete.' })
    process({
      type: 'item.completed',
      item: { id: 'final-1', type: 'agentMessage', text: 'Investigation complete.' }
    })
    process({ type: 'turn.completed', turn: { status: 'completed' } })

    const messages = output.filter(event => event.type === 'renderer.message.delta')
    expect(messages).toEqual([
      {
        type: 'renderer.message.delta',
        delta: 'Investigation complete.',
        force: false,
        planPrefix: true
      }
    ])
    expect(output.at(-1)).toMatchObject({
      type: 'renderer.done',
      answerMarkdown: 'Investigation complete.'
    })
  })

  it('keeps every unphased message after the last tool call', () => {
    const mapper = new CodexAppServerRendererEventMapper({ preStreamGraceMs: 0 })
    const output: Array<ReturnType<typeof mapper.process>[number]> = []
    const process = (event: unknown) => output.push(...mapper.process(event))
    const message = (id: string, text: string) => {
      process({ type: 'item.started', item: { id, type: 'agentMessage' } })
      process({ type: 'item.agentMessage.delta', itemId: id, delta: text })
      process({ type: 'item.completed', item: { id, type: 'agentMessage', text } })
    }

    message('progress-1', 'Let me run the tests.')
    process({ type: 'item.started', item: { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test' } })
    process({
      type: 'item.completed',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test', status: 'completed' }
    })
    message('final-1', 'The tests pass.')
    message('final-2', 'The fix is ready for review.')
    process({ type: 'turn.completed', turn: { status: 'completed' } })

    expect(output.at(-1)).toMatchObject({
      type: 'renderer.done',
      answerMarkdown: 'The tests pass.\n\nThe fix is ready for review.'
    })
  })

  it('discards unphased messages before any non-message work item', () => {
    for (const item of [
      { type: 'webSearch', query: 'release notes' },
      { type: 'mcpToolCall', server: 'docs', tool: 'search' },
      { type: 'collabAgentToolCall', tool: 'spawn_agent' }
    ]) {
      const mapper = new CodexAppServerRendererEventMapper({ preStreamGraceMs: 0 })
      const output: Array<ReturnType<typeof mapper.process>[number]> = []
      const process = (event: unknown) => output.push(...mapper.process(event))
      const message = (id: string, text: string) => {
        process({ type: 'item.started', item: { id, type: 'agentMessage' } })
        process({ type: 'item.completed', item: { id, type: 'agentMessage', text } })
      }

      message('progress-1', 'Let me look that up.')
      process({ type: 'item.started', item: { id: 'work-1', ...item } })
      process({ type: 'item.completed', item: { id: 'work-1', ...item } })
      message('final-1', 'Here is the answer.')
      process({ type: 'turn.completed', turn: { status: 'completed' } })

      expect(output.at(-1)).toMatchObject({
        type: 'renderer.done',
        answerMarkdown: 'Here is the answer.'
      })
    }
  })

  it('uses the phased completed text when the phase arrives after deltas', () => {
    const mapper = new CodexAppServerRendererEventMapper({ preStreamGraceMs: 0 })
    const output: Array<ReturnType<typeof mapper.process>[number]> = []
    const process = (event: unknown) => output.push(...mapper.process(event))

    process({ type: 'item.started', item: { id: 'narration', type: 'agentMessage' } })
    process({ type: 'item.agentMessage.delta', itemId: 'narration', delta: 'Narration draft.' })
    process({
      type: 'item.completed',
      item: { id: 'narration', type: 'agentMessage', phase: 'commentary', text: 'Narration.' }
    })
    process({ type: 'item.started', item: { id: 'answer', type: 'agentMessage' } })
    process({ type: 'item.agentMessage.delta', itemId: 'answer', delta: 'Draft answer.' })
    process({
      type: 'item.completed',
      item: { id: 'answer', type: 'agentMessage', phase: 'final_answer', text: 'Canonical answer.' }
    })
    process({ type: 'turn.completed', turn: { status: 'completed' } })

    expect(output.at(-1)).toMatchObject({
      type: 'renderer.done',
      answerMarkdown: 'Canonical answer.'
    })
  })

  it('suppresses reasoning thinking blocks', () => {
    const mapper = new CodexAppServerRendererEventMapper()

    const first = mapper.process({
      type: 'item.reasoning.textDelta',
      itemId: 'reasoning-1',
      delta: 'Inspecting the '
    })
    expect(first).toEqual([])

    const command = mapper.process({
      type: 'item.started',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test' }
    })
    expect(command.find(event => event.type === 'renderer.task.update')).toMatchObject({
      task: { id: 'cmd-1', title: '1. Command execution', status: 'in_progress' }
    })

    const second = mapper.process({
      type: 'item.reasoning.textDelta',
      itemId: 'reasoning-1',
      delta: 'event stream'
    })
    expect(second.some(event => event.type === 'renderer.task.update')).toBe(false)

    const sealed = mapper.process({
      type: 'item.completed',
      item: { id: 'reasoning-1', type: 'reasoning', content: ['Inspecting the event stream'] }
    })
    expect(sealed.some(event => event.type === 'renderer.task.update')).toBe(false)
  })

  it('holds the last finished task in_progress so the Slack header never claims completion mid-turn', () => {
    const mapper = new CodexAppServerRendererEventMapper()

    mapper.process({
      type: 'item.started',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test' }
    })

    // The command finishes, leaving nothing else running. Slack would show
    // a completed-task header, so the completion is held back and the task
    // stays presented as in_progress.
    const completed = mapper.process({
      type: 'item.completed',
      item: {
        id: 'cmd-1',
        type: 'commandExecution',
        command: 'pnpm test',
        aggregatedOutput: 'tests passed',
        status: 'completed'
      }
    })
    const heldUpdate = completed.find(event => event.type === 'renderer.task.update')
    expect(heldUpdate).toMatchObject({
      task: { id: 'cmd-1', status: 'in_progress' }
    })

    // The next command releases the held completion in the same batch,
    // ordered before the new task's in_progress update.
    const next = mapper.process({
      type: 'item.started',
      item: { id: 'cmd-2', type: 'commandExecution', command: 'pnpm build' }
    })
    const updates = next.filter(event => event.type === 'renderer.task.update')
    const firstIndex = updates.findIndex(
      update => update.type === 'renderer.task.update' && update.task.id === 'cmd-1'
    )
    const secondIndex = updates.findIndex(
      update => update.type === 'renderer.task.update' && update.task.id === 'cmd-2'
    )
    expect(updates[firstIndex]).toMatchObject({ task: { id: 'cmd-1', status: 'complete' } })
    expect(updates[secondIndex]).toMatchObject({ task: { id: 'cmd-2', status: 'in_progress' } })
    expect(firstIndex).toBeLessThan(secondIndex)

    // The final flush reports true statuses for everything.
    const done = mapper.flush()
    const finalStatuses = done
      .filter(event => event.type === 'renderer.task.update')
      .map(event => (event.type === 'renderer.task.update' ? event.task : null))
    expect(finalStatuses).toContainEqual(
      expect.objectContaining({ id: 'cmd-2', status: 'complete' })
    )
  })

  it('suppresses Codex reasoning summary sections', () => {
    const mapper = new CodexAppServerRendererEventMapper()

    expect(mapper.process({
      type: 'item.reasoning.summaryTextDelta',
      itemId: 'reasoning-1',
      summaryIndex: 0,
      delta: 'First section.'
    })).toEqual([])
    const events = mapper.process({
      type: 'item.reasoning.summaryTextDelta',
      itemId: 'reasoning-1',
      summaryIndex: 1,
      delta: 'Second section.'
    })
    expect(events).toEqual([])
  })

  it('parses Rust session output lines before mapping app-server notifications', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    mapper.process({
      eventKind: 'session.output.line',
      data: JSON.stringify({
        type: 'item.started',
        item: { id: 'msg-1', type: 'agentMessage', phase: 'final_answer' }
      })
    })
    const events = mapper.process({
      eventKind: 'session.output.line',
      data: JSON.stringify({
        type: 'turn.done',
        result: 'PONG'
      })
    })

    expect(events).toContainEqual({
      type: 'renderer.message.delta',
      delta: 'PONG',
      force: true,
      planPrefix: false
    })
    expect(events.at(-1)).toMatchObject({
      type: 'renderer.done',
      answerMarkdown: 'PONG'
    })
  })

  it('hydrates final answer text from Rust execution completion payloads', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    mapper.process({
      eventKind: 'session.output.line',
      data: JSON.stringify({
        type: 'item.started',
        item: { id: 'cmd-1', type: 'commandExecution', command: 'true' }
      })
    })

    const events = mapper.process({
      eventKind: 'session.execution_completed',
      data: {
        execution_id: 'exe-1',
        result_text: 'TERMINAL_RESULT_OK'
      }
    })

    expect(events).toContainEqual({
      type: 'renderer.message.delta',
      delta: 'TERMINAL_RESULT_OK',
      force: true,
      planPrefix: true
    })
    expect(events.at(-1)).toMatchObject({
      type: 'renderer.done',
      answerMarkdown: 'TERMINAL_RESULT_OK'
    })
  })

  it('maps Rust activity summary events to renderer status updates', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const events = mapper.process({
      eventKind: 'session.activity_summary',
      data: {
        execution_id: 'exe-1',
        summary: 'The agent is inspecting App Server events.'
      }
    })

    expect(events).toEqual([
      {
        type: 'renderer.status',
        status: 'The agent is inspecting App Server events.'
      }
    ])
  })

  it('maps app-server agent message deltas keyed by turnId', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const events = mapper.process({
      eventKind: 'session.output.line',
      data: JSON.stringify({
        type: 'item.agentMessage.delta',
        turnId: 'turn-1',
        delta: 'PONG 1'
      })
    })

    expect(mapper.flush()).toContainEqual({
      type: 'renderer.message.delta',
      delta: 'PONG 1',
      force: true,
      planPrefix: false
    })
    expect(events).toEqual([])
  })

  it('accepts already-parsed Rust session output payloads from API clients', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    mapper.process({
      eventKind: 'session.output.line',
      data: {
        type: 'item.started',
        item: { id: 'msg-1', type: 'agentMessage', phase: 'final_answer' }
      }
    })

    const events = mapper.process({
      eventKind: 'session.output.line',
      data: {
        type: 'turn.done',
        result: 'PONG'
      }
    })

    expect(events).toContainEqual({
      type: 'renderer.message.delta',
      delta: 'PONG',
      force: true,
      planPrefix: false
    })
  })

  it('maps thread name updates without making them Slack-specific', () => {
    const mapper = new CodexAppServerRendererEventMapper()

    expect(
      mapper.process({
        type: 'thread/name/updated',
        name: 'Investigate staging deploy'
      })
    ).toEqual([{ type: 'renderer.title.update', title: 'Investigate staging deploy' }])
  })

  it('accepts App Server slash-method notifications from Slackbotv2 streams', async () => {
    const titles: string[] = []
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'thread/name/updated',
            params: { threadId: 'thread-1', threadName: 'Investigate staging deploy' }
          },
          {
            method: 'turn/plan/updated',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              explanation: 'Implementation plan',
              plan: [{ step: 'Inspect App Server events', status: 'completed' }]
            }
          },
          {
            method: 'item/reasoning/summaryTextDelta',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              itemId: 'reasoning-1',
              summaryIndex: 0,
              delta: 'Inspecting the event stream'
            }
          },
          {
            method: 'item/agentMessage/delta',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              itemId: 'answer-1',
              delta: 'Done.'
            }
          },
          {
            method: 'turn/completed',
            params: {
              threadId: 'thread-1',
              turn: { id: 'turn-1', items: [], status: 'completed' }
            }
          }
        ]),
        {
          onRendererEvent(event) {
            if (event.type === 'renderer.title.update') titles.push(event.title)
          }
        }
      )
    )

    expect(titles).toEqual(['Investigate staging deploy'])
    expect(chunks).toContainEqual({ type: 'plan_update', title: 'Implementation plan' })
    expect(chunks).toContainEqual({
      type: 'task_update',
      id: 'plan-1',
      title: 'Inspect App Server events',
      status: 'complete'
    })
    expect(chunks.some(chunk => chunk.type === 'task_update' && chunk.title === 'Thinking')).toBe(
      false
    )
    expect(chunks).toContainEqual({ type: 'markdown_text', text: 'Done.' })
  })

  it('suppresses repeated reasoning deltas from Chat SDK output', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/reasoning/summaryTextDelta',
            params: {
              itemId: 'reasoning-1',
              delta: 'Inspecting '
            }
          },
          {
            method: 'item/reasoning/summaryTextDelta',
            params: {
              itemId: 'reasoning-1',
              delta: 'the event stream'
            }
          },
          {
            method: 'turn/completed',
            params: {
              turn: { id: 'turn-1', items: [], status: 'completed' }
            }
          }
        ])
      )
    )

    expect(chunks.some(chunk => chunk.type === 'task_update' && chunk.title === 'Thinking')).toBe(
      false
    )
  })

  it('streams command details once and command output incrementally', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/started',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'cmd-1',
                type: 'commandExecution',
                command: 'echo one && echo two',
                status: 'inProgress'
              }
            }
          },
          {
            method: 'item/commandExecution/outputDelta',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              itemId: 'cmd-1',
              delta: 'one\n'
            }
          },
          {
            method: 'item/commandExecution/outputDelta',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              itemId: 'cmd-1',
              delta: 'two\n'
            }
          },
          {
            method: 'item/completed',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'cmd-1',
                type: 'commandExecution',
                command: 'echo one && echo two',
                status: 'completed',
                aggregatedOutput: 'one\ntwo\n',
                exitCode: 0
              }
            }
          }
        ]),
        { taskOutput: 'full' }
      )
    )

    const taskChunks = chunks.filter(
      (chunk): chunk is Extract<(typeof chunks)[number], { type: 'task_update' }> =>
        chunk.type === 'task_update' && chunk.id === 'cmd-1'
    )
    expect(taskChunks.filter(chunk => chunk.details).map(chunk => chunk.details)).toEqual([
      '```sh\necho one && echo two\n```'
    ])
    expect(taskChunks.filter(chunk => chunk.output).map(chunk => chunk.output)).toEqual([
      'one\n',
      'two\n'
    ])
    expect(taskChunks.at(-1)).toMatchObject({
      id: 'cmd-1',
      status: 'complete'
    })
  })

  it('omits command output before task updates by default', async () => {
    const largeOutput = 'large-context-line\n'.repeat(1_000)
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/started',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'cmd-1',
                type: 'commandExecution',
                command: 'gh run view --log',
                status: 'inProgress'
              }
            }
          },
          {
            method: 'item/commandExecution/outputDelta',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              itemId: 'cmd-1',
              delta: largeOutput.slice(0, 5_000)
            }
          },
          {
            method: 'item/commandExecution/outputDelta',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              itemId: 'cmd-1',
              delta: largeOutput.slice(5_000)
            }
          },
          {
            method: 'item/completed',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'cmd-1',
                type: 'commandExecution',
                command: 'gh run view --log',
                status: 'completed',
                aggregatedOutput: largeOutput,
                exitCode: 0
              }
            }
          }
        ])
      )
    )

    const taskChunks = chunks.filter(
      (chunk): chunk is Extract<(typeof chunks)[number], { type: 'task_update' }> =>
        chunk.type === 'task_update' && chunk.id === 'cmd-1'
    )
    expect(taskChunks.map(chunk => chunk.output).filter(Boolean)).toEqual([])
    expect(taskChunks.some(chunk => chunk.details?.includes('gh run view --log'))).toBe(true)
    expect(taskChunks.at(-1)).toMatchObject({
      id: 'cmd-1',
      status: 'complete'
    })
    expect(JSON.stringify(taskChunks)).not.toContain('large-context-line')
  })

  it('preserves full command output in task updates', async () => {
    const longSuffix = 'x'.repeat(13_000)
    const aggregatedOutput = `one\ntwo\nthree\nfour\nfive\n${longSuffix}`
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/completed',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'cmd-1',
                type: 'commandExecution',
                command: 'cat long-output.log',
                status: 'completed',
                aggregatedOutput,
                exitCode: 0
              }
            }
          }
        ]),
        { taskOutput: 'full' }
      )
    )

    const taskChunk = chunks.find(
      (chunk): chunk is Extract<(typeof chunks)[number], { type: 'task_update' }> =>
        chunk.type === 'task_update' && chunk.id === 'cmd-1'
    )
    expect(taskChunk?.output).toContain(aggregatedOutput)
    expect(taskChunk?.output).not.toContain('// truncated')
    expect(taskChunk?.output).not.toContain('/* truncated */')
    expect(taskChunk?.output).not.toContain('[output truncated]')
    expect(taskChunk?.output).not.toContain('[truncated')
  })

  it('preserves full file change diffs in task updates', async () => {
    const longLine = `+${'diff-line'.repeat(400)}`
    const diff = ['diff --git a/file.txt b/file.txt', '@@ -1 +1 @@', '-old', longLine].join('\n')
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/completed',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'file-1',
                type: 'fileChange',
                status: 'completed',
                changes: [{ path: 'file.txt', diff }]
              }
            }
          }
        ]),
        { taskOutput: 'full' }
      )
    )

    const taskChunk = chunks.find(
      (chunk): chunk is Extract<(typeof chunks)[number], { type: 'task_update' }> =>
        chunk.type === 'task_update' && chunk.id === 'file-1'
    )
    expect(taskChunk?.output).toContain(diff)
    expect(taskChunk?.output).not.toContain('// truncated')
    expect(taskChunk?.output).not.toContain('/* truncated */')
    expect(taskChunk?.output).not.toContain('[output truncated]')
    expect(taskChunk?.output).not.toContain('[truncated')
  })

  it('omits binary command output from task updates', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/completed',
            params: {
              threadId: 'thread-1',
              turnId: 'turn-1',
              item: {
                id: 'cmd-1',
                type: 'commandExecution',
                command: 'head -40 $(which centaur-tools)',
                status: 'completed',
                aggregatedOutput: `ELF\u0000\u0001\u0002\u0003${'\u0004'.repeat(16)}`,
                exitCode: 0
              }
            }
          }
        ]),
        { taskOutput: 'full' }
      )
    )

    const taskChunk = chunks.find(
      (chunk): chunk is Extract<(typeof chunks)[number], { type: 'task_update' }> =>
        chunk.type === 'task_update' && chunk.id === 'cmd-1'
    )
    expect(taskChunk?.output).toContain('[binary output omitted;')
    expect(taskChunk?.output).not.toContain('\u0000')
  })

  it('suppresses the live delta instead of interleaving when the recomposed answer diverges from streamed text', () => {
    // Two concurrent final-answer items compose as separate paragraphs. Growing A (a
    // non-trailing component) after B was already streamed shifts B's bytes, so
    // a byte-offset slice would re-read and re-emit B, duplicating it
    // ("Hello world." -> "Hello world.world."). The guard refuses the
    // non-continuation and freezes at the clean prefix instead, and records the
    // divergence once for the metric.
    const logs: string[] = []
    const mapper = new CodexAppServerRendererEventMapper({
      logInfo: event => logs.push(event)
    })

    const deltas: string[] = []
    const run = (event: unknown) => {
      for (const out of mapper.process(event)) {
        if (out.type === 'renderer.message.delta') deltas.push(out.delta)
      }
    }

    // A task makes the plan visible so answer deltas stream immediately.
    run({ type: 'item.started', item: { id: 'cmd-1', type: 'commandExecution', command: 'true' } })
    run({ type: 'item.started', item: { id: 'A', type: 'agentMessage', phase: 'final_answer' } })
    run({ type: 'item.started', item: { id: 'B', type: 'agentMessage', phase: 'final_answer' } })
    run({ type: 'item.agentMessage.delta', itemId: 'A', delta: 'Hello ' })
    run({ type: 'item.agentMessage.delta', itemId: 'B', delta: 'world.' })
    // A grows after B was already streamed: a byte-offset slice would duplicate
    // "world." here. The guard suppresses the non-continuation instead.
    run({ type: 'item.agentMessage.delta', itemId: 'A', delta: 'there ' })

    const streamed = deltas.join('')
    expect(streamed).toBe('Hello \n\nworld.')
    expect(streamed).not.toContain('world.world.')
    expect(logs).toContain('codex_renderer_stream_divergence_suppressed')
    // The signal is recorded once per render, not on every subsequent event.
    expect(logs.filter(event => event === 'codex_renderer_stream_divergence_suppressed')).toHaveLength(
      1
    )
  })

  it('marks open tasks as errors on Rust session failures and emits done', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    mapper.process({
      type: 'item.started',
      item: { id: 'cmd-1', type: 'commandExecution', command: 'kubectl get pods' }
    })

    const events = mapper.process({
      eventKind: 'session.execution_failed',
      data: { error: 'sandbox exited' }
    })

    expect(events).toContainEqual({
      type: 'renderer.task.update',
      task: {
        id: 'cmd-1',
        title: '1. Command execution',
        status: 'error',
        details: undefined,
        output: undefined
      },
      flush: true
    })
    expect(events.at(-1)).toMatchObject({
      type: 'renderer.done',
      error: 'sandbox exited'
    })
  })

  it('emits interrupted final text for cancelled Rust sessions', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            type: 'item.started',
            item: { id: 'cmd-1', type: 'commandExecution', command: 'sleep 60' }
          },
          {
            eventKind: 'session.execution_cancelled',
            data: { error: 'Execution interrupted.' }
          }
        ])
      )
    )

    expect(chunks.filter(chunk => chunk.type === 'markdown_text')).toEqual([
      {
        type: 'markdown_text',
        text: 'Execution interrupted.'
      }
    ])
  })

  it('emits interrupted final text when the interrupted turn precedes cancellation', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            type: 'item.started',
            item: { id: 'cmd-1', type: 'commandExecution', command: 'sleep 60' }
          },
          { type: 'turn.completed', turn: { id: 'turn-1', status: 'interrupted' } },
          {
            eventKind: 'session.execution_cancelled',
            data: { error: 'Execution interrupted.' }
          }
        ])
      )
    )

    expect(chunks.filter(chunk => chunk.type === 'markdown_text')).toEqual([
      {
        type: 'markdown_text',
        text: 'Execution interrupted.'
      }
    ])
  })

  it('ends cancelled Rust sessions silently with silentInterrupt', async () => {
    const events: RendererEvent[] = []
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            type: 'item.started',
            item: { id: 'cmd-1', type: 'commandExecution', command: 'sleep 60' }
          },
          {
            eventKind: 'session.execution_cancelled',
            data: { reason: 'turn_interrupted' }
          }
        ]),
        { silentInterrupt: true, onRendererEvent: event => void events.push(event) }
      )
    )

    expect(chunks.filter(chunk => chunk.type === 'markdown_text')).toEqual([])
    expect(events.at(-1)).toMatchObject({ type: 'renderer.done', interrupted: true })
  })

  it('ends silently on an interrupted turn with silentInterrupt', async () => {
    const events: RendererEvent[] = []
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            type: 'item.started',
            item: { id: 'cmd-1', type: 'commandExecution', command: 'sleep 60' }
          },
          { type: 'turn.completed', turn: { id: 'turn-1', status: 'interrupted' } }
        ]),
        { silentInterrupt: true, onRendererEvent: event => void events.push(event) }
      )
    )

    expect(chunks.filter(chunk => chunk.type === 'markdown_text')).toEqual([])
    expect(events.at(-1)).toMatchObject({ type: 'renderer.done', interrupted: true })
  })

  it('keeps partial answer text when a silent interrupt stops the turn', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            type: 'item.completed',
            item: { id: 'msg-1', type: 'agentMessage', phase: 'final_answer', text: 'Partial answer' }
          },
          {
            eventKind: 'session.execution_cancelled',
            data: { reason: 'turn_interrupted' }
          }
        ]),
        { silentInterrupt: true }
      )
    )

    const text = chunks
      .filter(chunk => chunk.type === 'markdown_text')
      .map(chunk => chunk.text)
      .join('')
    expect(text).toBe('Partial answer')
  })
})

async function collect<T>(source: AsyncIterable<T>): Promise<T[]> {
  const out: T[] = []
  for await (const item of source) out.push(item)
  return out
}

async function* toAsyncIterable<T>(source: Iterable<T>): AsyncIterable<T> {
  for (const item of source) yield item
}

describe('codexAppServerToRendererEvents', () => {
  it('flushes buffered answer text and emits renderer.done when the source ends without a terminal event', () => {
    const events = codexAppServerToRendererEvents([
      {
        type: 'item.started',
        item: { id: 'msg-1', type: 'agentMessage', phase: 'final_answer' }
      },
      {
        type: 'item.agentMessage.delta',
        itemId: 'msg-1',
        delta: 'Final answer text.'
      }
    ])

    const done = events.find(event => event.type === 'renderer.done')
    expect(done).toMatchObject({
      type: 'renderer.done',
      answerMarkdown: 'Final answer text.'
    })
  })
})

describe('isRetryableCodexErrorNotification', () => {
  const retryable = {
    method: 'error',
    params: {
      error: {
        message: 'Reconnecting... 1/5',
        additionalDetails: 'stream disconnected before completion: provider error'
      },
      willRetry: true
    }
  }

  it('recognizes Codex reconnect error notifications', () => {
    expect(isRetryableCodexErrorNotification(retryable)).toBe(true)
    expect(
      isRetryableCodexErrorNotification({
        type: 'error',
        error: { message: 'Reconnecting... 1/5' },
        willRetry: true
      })
    ).toBe(true)
  })

  it('does not treat exhausted or terminal turn failures as retryable', () => {
    expect(
      isRetryableCodexErrorNotification({
        ...retryable,
        params: { ...retryable.params, willRetry: false }
      })
    ).toBe(false)
    expect(
      isRetryableCodexErrorNotification({
        type: 'turn.failed',
        error: { message: 'Reconnecting... 2/5' }
      })
    ).toBe(false)
  })
})

describe('CodexAppServerRendererEventMapper retryable errors', () => {
  it('does not fail the mapper on retryable Codex error notifications', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const events = mapper.process({
      method: 'error',
      params: {
        error: {
          message: 'Reconnecting... 1/5',
          additionalDetails: 'stream disconnected before completion: provider error'
        },
        willRetry: true
      }
    })
    expect(events.some(event => event.type === 'renderer.done')).toBe(false)
    expect(mapper.isDone()).toBe(false)
  })

  it('fails the mapper on non-retryable Codex error notifications', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const events = mapper.process({
      method: 'error',
      params: {
        error: {
          message: 'Reconnecting... 5/5',
          additionalDetails: 'stream disconnected before completion: provider error'
        },
        willRetry: false
      }
    })
    const done = events.find(event => event.type === 'renderer.done')
    expect(mapper.isDone()).toBe(true)
    expect(done).toMatchObject({
      type: 'renderer.done',
      error:
        'Reconnecting... 5/5: stream disconnected before completion: provider error'
    })
  })
})

describe('background agent task cards', () => {
  it('tracks a Claude background agent from launch to its summary', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const item = {
      id: 'agent-1',
      type: 'dynamicToolCall',
      tool: 'BackgroundAgent',
      arguments: {
        description: 'Research card prices',
        subagent_type: 'general-purpose'
      }
    }

    expect(
      mapper.process({
        type: 'item.started',
        item: { ...item, status: 'inProgress' }
      })
    ).toContainEqual(
      expect.objectContaining({
        type: 'renderer.task.update',
        task: expect.objectContaining({
          id: 'agent-1',
          title: 'Agent: Research card prices',
          status: 'in_progress'
        })
      })
    )

    expect(
      mapper.process({
        type: 'item.completed',
        item: {
          ...item,
          status: 'completed',
          success: true,
          contentItems: [{ type: 'inputText', text: 'Prices are up 4%.' }]
        }
      })
    ).toContainEqual(
      expect.objectContaining({
        type: 'renderer.task.update',
        task: expect.objectContaining({
          id: 'agent-1',
          output: [expect.objectContaining({ text: 'Prices are up 4%.' })]
        })
      })
    )
  })

  it('leaves other dynamic tool calls without task cards', () => {
    const mapper = new CodexAppServerRendererEventMapper()
    const events = mapper.process({
      type: 'item.started',
      item: {
        id: 'tool-1',
        type: 'dynamicToolCall',
        tool: 'WebSearch',
        arguments: {}
      }
    })
    expect(events.some(event => event.type === 'renderer.task.update')).toBe(false)
  })
})

describe('summarizedTasks mode', () => {
  it('renders activity summaries and Thinking reasoning blocks while hiding raw tool calls', async () => {
    const chunks = await collect(
      codexAppServerToChatSdkStream(
        toAsyncIterable([
          {
            method: 'item/reasoning/textDelta',
            params: { threadId: 't-1', turnId: 'turn-1', itemId: 'r-1', delta: 'Inspecting ' }
          },
          {
            method: 'item/reasoning/textDelta',
            params: { threadId: 't-1', turnId: 'turn-1', itemId: 'r-1', delta: 'the billing config.' }
          },
          {
            method: 'item/started',
            params: {
              threadId: 't-1',
              turnId: 'turn-1',
              item: { id: 'mcp-1', type: 'mcpToolCall', server: 'centaur', tool: 'centaur_search', status: 'inProgress' }
            }
          },
          {
            method: 'item/started',
            params: {
              threadId: 't-1',
              turnId: 'turn-1',
              item: { id: 'cmd-1', type: 'commandExecution', command: 'rg billing', status: 'inProgress' }
            }
          },
          {
            eventKind: 'session.activity_summary',
            data: { execution_id: 'exe-1', summary: "I'm checking the billing config" }
          },
          {
            eventKind: 'session.activity_summary',
            data: { execution_id: 'exe-1', summary: "I'm checking the billing config" }
          },
          {
            eventKind: 'session.activity_summary',
            data: { execution_id: 'exe-1', summary: 'I found two stale keys' }
          },
          {
            method: 'item/agentMessage/delta',
            params: { threadId: 't-1', turnId: 'turn-1', itemId: 'msg-1', delta: 'All done.' }
          },
          {
            eventKind: 'session.execution_completed',
            data: { execution_id: 'exe-1', result_text: 'All done.' }
          }
        ]),
        { summarizedTasks: true }
      )
    )

    const taskChunks = chunks.filter(
      (chunk): chunk is Extract<(typeof chunks)[number], { type: 'task_update' }> =>
        chunk.type === 'task_update'
    )
    expect(taskChunks.some(chunk => chunk.title.includes('Command execution'))).toBe(false)
    expect(taskChunks.some(chunk => chunk.id === 'mcp-1')).toBe(false)
    expect(taskChunks).toContainEqual({
      type: 'task_update',
      id: 'thinking',
      title: 'Thinking',
      status: 'in_progress',
      details: 'Inspecting the billing config.'
    })
    expect(taskChunks).toContainEqual({
      type: 'task_update',
      id: 'thinking',
      title: 'Thinking',
      status: 'complete'
    })
    const summaryTitles = Array.from(
      new Set(taskChunks.filter(chunk => chunk.id.startsWith('summary-')).map(chunk => chunk.title))
    )
    expect(summaryTitles).toEqual(["I'm checking the billing config", 'I found two stale keys'])
    const finalStatusById = new Map(taskChunks.map(chunk => [chunk.id, chunk.status]))
    expect(Array.from(finalStatusById.values()).every(status => status === 'complete')).toBe(true)
    expect(chunks).toContainEqual({ type: 'markdown_text', text: 'All done.' })
  })

  it('separates reasoning summary sections and emits renderer.status alongside summary tasks', () => {
    const mapper = new CodexAppServerRendererEventMapper({ summarizedTasks: true })
    mapper.process({
      type: 'item.reasoning.summaryTextDelta',
      itemId: 'r-1',
      summaryIndex: 0,
      delta: 'First thought.'
    })
    const second = mapper.process({
      type: 'item.reasoning.summaryTextDelta',
      itemId: 'r-1',
      summaryIndex: 1,
      delta: 'Second thought.'
    })
    expect(second).toContainEqual({
      type: 'renderer.task.update',
      task: expect.objectContaining({
        id: 'thinking',
        title: 'Thinking',
        status: 'in_progress',
        details: [expect.objectContaining({ text: 'First thought.\n\nSecond thought.' })]
      }),
      flush: true
    })

    const statusEvents = mapper.process({
      eventKind: 'session.activity_summary',
      data: { execution_id: 'exe-1', summary: "I'm reviewing the logs" }
    })
    expect(statusEvents[0]).toEqual({
      type: 'renderer.status',
      status: "I'm reviewing the logs"
    })
    expect(statusEvents).toContainEqual({
      type: 'renderer.task.update',
      task: expect.objectContaining({
        id: 'thinking',
        title: 'Thinking',
        status: 'complete'
      }),
      flush: true
    })
    expect(statusEvents).toContainEqual({
      type: 'renderer.task.update',
      task: expect.objectContaining({
        title: "I'm reviewing the logs",
        status: 'in_progress'
      }),
      flush: true
    })
  })

  it('preserves accumulated Thinking text when an activity summary arrives mid-reasoning', () => {
    const mapper = new CodexAppServerRendererEventMapper({ summarizedTasks: true })
    mapper.process({
      type: 'item.reasoning.textDelta',
      itemId: 'r-1',
      delta: 'Checking the first part '
    })
    mapper.process({
      eventKind: 'session.activity_summary',
      data: { execution_id: 'exe-1', summary: "I'm checking the config" }
    })
    const continued = mapper.process({
      type: 'item.reasoning.textDelta',
      itemId: 'r-1',
      delta: 'and the tail.'
    })
    expect(continued).toContainEqual({
      type: 'renderer.task.update',
      task: expect.objectContaining({
        id: 'thinking',
        title: 'Thinking',
        status: 'in_progress',
        details: [expect.objectContaining({ text: 'Checking the first part and the tail.' })]
      }),
      flush: true
    })
  })

  it('reuses one rolling Thinking card across reasoning items, ID-less deltas, and caps long text', () => {
    const mapper = new CodexAppServerRendererEventMapper({ summarizedTasks: true })
    mapper.process({ type: 'item.reasoning.textDelta', delta: 'Token ' })
    const second = mapper.process({ type: 'item.reasoning.textDelta', delta: 'stream.' })
    expect(second).toContainEqual({
      type: 'renderer.task.update',
      task: expect.objectContaining({
        id: 'thinking',
        details: [expect.objectContaining({ text: 'Token stream.' })]
      }),
      flush: true
    })

    // A new reasoning item with a huge stream caps at 512 chars and stops re-emitting.
    mapper.process({ type: 'item.reasoning.textDelta', itemId: 'r-2', delta: 'a'.repeat(600) })
    const afterCap = mapper.process({
      type: 'item.reasoning.textDelta',
      itemId: 'r-2',
      delta: 'more text after cap'
    })
    expect(afterCap).toEqual([])
  })

  it('prefers summaryTextDelta over raw textDelta for the same reasoning item', () => {
    const mapper = new CodexAppServerRendererEventMapper({ summarizedTasks: true })
    mapper.process({
      type: 'item.reasoning.summaryTextDelta',
      itemId: 'r-1',
      summaryIndex: 0,
      delta: 'Clean summary.'
    })
    const raw = mapper.process({
      type: 'item.reasoning.textDelta',
      itemId: 'r-1',
      delta: 'raw chain of thought'
    })
    expect(raw).toEqual([])
  })
})
