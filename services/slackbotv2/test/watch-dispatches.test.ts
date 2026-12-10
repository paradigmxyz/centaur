import { describe, expect, test } from 'bun:test'
import {
  createWatchDispatchPoller,
  parseSlackWatchThreadKey,
  type WatchDispatchRow
} from '../src/watch-dispatches'
import type { SlackbotV2 } from '../src/types'

describe('parseSlackWatchThreadKey', () => {
  test('parses default Slack thread keys', () => {
    expect(parseSlackWatchThreadKey('slack:C123:1700000.001')).toEqual({
      threadId: 'slack:C123:1700000.001'
    })
    expect(parseSlackWatchThreadKey('slack:T999:C123:1700000.001')).toEqual({
      threadId: 'slack:T999:C123:1700000.001'
    })
  })

  test('parses named bot Slack thread keys', () => {
    expect(parseSlackWatchThreadKey('slack:bot:ops-bot:C123:1700000.001')).toEqual({
      botSlug: 'ops-bot',
      threadId: 'slack:C123:1700000.001'
    })
    expect(parseSlackWatchThreadKey('slack:bot:')).toBeNull()
    expect(parseSlackWatchThreadKey('github:org/repo#1')).toBeNull()
  })
})

describe('createWatchDispatchPoller', () => {
  test('claims, renders via default or named bot, and marks delivered', async () => {
    const queries: Array<{ sql: string; params?: unknown[] }> = []
    const rows: WatchDispatchRow[] = [
      {
        id: 'wd_1',
        thread_key: 'slack:C123:111.222',
        execution_id: 'exe_1',
        resource_key: 'github:pr:org/repo#42',
        role: 'pr-shepherd',
        kinds: ['github.ci_failed']
      },
      {
        id: 'wd_2',
        thread_key: 'slack:bot:helper:C999:333.444',
        execution_id: 'exe_2',
        resource_key: 'github:pr:org/repo#43',
        role: 'reviewer',
        kinds: ['github.review_submitted']
      }
    ]

    const renderedDefault: unknown[] = []
    const renderedHelper: unknown[] = []
    const defaultBot = {
      renderWatchExecution: async (input: unknown) => {
        renderedDefault.push(input)
        return 'delivered' as const
      }
    } as unknown as SlackbotV2
    const helperBot = {
      renderWatchExecution: async (input: unknown) => {
        renderedHelper.push(input)
        return 'delivered' as const
      }
    } as unknown as SlackbotV2

    const poller = createWatchDispatchPoller({
      pool: {
        query: (async (sql: string, params?: unknown[]) => {
          queries.push({ sql, params })
          if (sql.includes('WITH claimed AS')) {
            return { rows }
          }
          return { rows: [] }
        }) as unknown as import('pg').Pool['query']
      },
      defaultBot,
      botRegistry: {
        get: slug => (slug === 'helper' ? helperBot : undefined)
      }
    })

    const count = await poller.pollOnce()
    expect(count).toBe(2)
    expect(renderedDefault).toEqual([
      {
        dispatchId: 'wd_1',
        executionId: 'exe_1',
        summary: 'Watch wake for github:pr:org/repo#42 (pr-shepherd): github.ci_failed',
        threadId: 'slack:C123:111.222'
      }
    ])
    expect(renderedHelper).toEqual([
      {
        dispatchId: 'wd_2',
        executionId: 'exe_2',
        summary: 'Watch wake for github:pr:org/repo#43 (reviewer): github.review_submitted',
        threadId: 'slack:C999:333.444'
      }
    ])
    const deliveredUpdates = queries.filter(q => q.sql.includes('SET delivered_at = now()'))
    expect(deliveredUpdates.length).toBe(2)
  })

  test('releases lease for retry on deferred render and ignores missing watch table (42P01)', async () => {
    const queries: Array<{ sql: string; params?: unknown[] }> = []
    const poller = createWatchDispatchPoller({
      pool: {
        query: (async (sql: string, params?: unknown[]) => {
          queries.push({ sql, params })
          if (sql.includes('WITH claimed AS')) {
            return {
              rows: [
                {
                  id: 'wd_defer',
                  thread_key: 'slack:C123:111.222',
                  execution_id: 'exe_defer',
                  resource_key: 'github:pr:org/repo#1',
                  role: 'default',
                  kinds: ['github.comment']
                }
              ]
            }
          }
          return { rows: [] }
        }) as unknown as import('pg').Pool['query']
      },
      defaultBot: {
        renderWatchExecution: async () => 'deferred' as const
      } as unknown as SlackbotV2
    })

    await poller.pollOnce()
    expect(queries.some(q => q.sql.includes('SET delivered_at = now()'))).toBe(false)
    expect(queries.some(q => q.sql.includes('make_interval(secs => $2)'))).toBe(true)

    const missingTablePoller = createWatchDispatchPoller({
      pool: {
        query: (async () => {
          const err = new Error('relation "watch.watch_dispatches" does not exist') as Error & {
            code: string
          }
          err.code = '42P01'
          throw err
        }) as unknown as import('pg').Pool['query']
      },
      defaultBot: {} as SlackbotV2
    })
    expect(await missingTablePoller.pollOnce()).toBe(0)
  })
})
