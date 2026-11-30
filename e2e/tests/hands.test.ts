// A nanocode conversation can check out a hand, a Linux box from api-rs's warm
// pool bound to the thread's channel principal, and keep it across turns. A
// credential granted to the channel principal is injected by the hand's own
// iron-proxy sidecar; the model sees checkout and command results as tool
// outputs; a later turn's checkout returns the same hand with its files; and a
// hand nobody uses expires, is deleted, and the pool refills.
import { afterAll, expect, test } from 'bun:test'
import { randomUUID } from 'node:crypto'
import {
  CHANNEL,
  cluster,
  db,
  eventually,
  hands,
  ironControl,
  model,
  releaseSandboxesAfterAll,
  slack,
  turnTimeoutMs
} from '../lib'

releaseSandboxesAfterAll()

const consoleApi = ironControl.api
// The fake model server serves the echo path on the provider hosts.
const ECHO_HOST = 'api.openai.com'
// Marks the secrets this file creates, so they can be found and removed.
const LABELS = { e2e: 'hands' }
// e2e/infra/values.yaml sets hands.leaseSeconds to 90; the pool sweeps every 15 s.
const EXPIRY_TIMEOUT_MS = 4 * 60_000

async function removeSwappedSecrets(): Promise<void> {
  const { data } = await consoleApi.ok('GET', '/api/v1/static_secrets?labels[e2e]=hands&limit=200')
  for (const secret of data) await consoleApi.ok('DELETE', `/api/v1/static_secrets/${secret.id}`)
}

afterAll(removeSwappedSecrets)

test('a thread keeps its hand across turns, and an unused hand expires', async () => {
  await removeSwappedSecrets()
  // A first turn creates the conversation's session and channel principal, so
  // the credential below can be granted before the hand is checked out.
  const thread = await slack.mention('--nanocode Say hello.', model.says('Hello.'))
  expect((await thread.nextBrainTurn()).reply).toBe('Hello.')

  const marker = `e2e-${randomUUID().slice(0, 8)}`
  const echo = randomUUID().slice(0, 8)
  const credential = `e2e-hand-credential-${randomUUID().slice(0, 8)}`

  // A static secret granted to the channel principal: the hand's proxy is bound
  // to that principal when it is leased, and substitutes this value on the wire.
  const foreignId = `e2e-hand-${randomUUID().slice(0, 8)}`
  const { data: secret } = await consoleApi.ok('PUT', `/api/v1/static_secrets/${foreignId}`, {
    data: {
      labels: LABELS,
      inject_config: { header: 'X-E2E-Credential' },
      source: { source_type: 'control_plane', secret: credential, config: {} },
      rules: [{ host: ECHO_HOST, paths: ['/_e2e/echo/*'] }]
    }
  })
  const principalId = await ironControl.slackChannelPrincipalId(CHANNEL.id)
  const { data: grant } = await consoleApi.ok('POST', '/api/v1/grants', {
    data: { principal_id: principalId, static_secret_id: secret.id }
  })

  // Turn one: check out, write a file, and make exactly one credentialed
  // request through the hand's sidecar. The request does not retry: a hand is
  // usable as soon as checkout returns it.
  const first = model.sequence(
    [
      { tool: 'centaur_hand_checkout' },
      {
        run: [
          `printf '%s' '${marker}' > kept.txt`,
          `curl -fsS https://${ECHO_HOST}/_e2e/echo/${echo}`
        ].join('\n')
      }
    ],
    'Turn one done.'
  )
  await thread.mention('Check out a hand and run a command on it.', first)
  const turnOne = await thread.nextBrainTurn()
  expect(turnOne.reply).toBe('Turn one done.')
  expect(turnOne.execution.status).toBe('completed')

  // The hand outlives the turn: it is still leased to the thread, bound to the
  // channel principal.
  const lease = await hands.lease(thread)
  expect(lease).toBeDefined()
  expect(lease!.state).toBe('leased')
  expect(lease!.size).toBe('default')
  expect(lease!.lease_id).toStartWith('hls_')
  expect(lease!.principal).toBe(principalId)
  const leasedPod = await cluster.pod(lease!.pod_name)
  expect(leasedPod?.labels['centaur.ai/workload']).toBe('hand')
  expect(leasedPod?.labels['centaur.ai/hand-id']).toBe(lease!.id)

  const firstOutputs = await model.toolOutputs(first)
  expect(firstOutputs.some(output => output.includes(`Hand \`${lease!.id}\` is checked out`))).toBe(true)

  // The one request went out through the hand's sidecar proxy, which
  // substituted the channel principal's credential.
  const echoes = await eventually(`the hand's one proxied request`, turnTimeoutMs, async () => {
    const seen = await model.echoes(echo)
    return seen.length === 1 ? seen : undefined
  })
  expect(echoes).toEqual([credential])

  // Turn two: checking out again returns the same hand, files included.
  const second = model.sequence([{ tool: 'centaur_hand_checkout' }, { run: 'cat kept.txt' }], 'Turn two done.')
  await thread.mention('Use the hand again.', second)
  const turnTwo = await thread.nextBrainTurn()
  expect(turnTwo.reply).toBe('Turn two done.')
  expect(turnTwo.execution.status).toBe('completed')
  const secondOutputs = await model.toolOutputs(second)
  // Only turn two's checkout says "already": turn one's outputs are in the
  // conversation history too.
  expect(secondOutputs.some(output => output.includes(`Hand \`${lease!.id}\` is already checked out`))).toBe(true)
  expect(secondOutputs.some(output => output.includes(marker))).toBe(true)
  const stillLeased = await hands.lease(thread)
  expect(stillLeased?.id).toBe(lease!.id)
  expect(stillLeased?.lease_id).toBe(lease!.lease_id)

  await consoleApi.ok('DELETE', `/api/v1/grants/${grant.id}`)

  // Nobody uses the hand any more: its lease expires, the sweeper deletes the
  // pod and the row, and the pool refills with a fresh hand.
  await eventually(`hand ${lease!.id} to expire and be deleted`, EXPIRY_TIMEOUT_MS, async () =>
    (await hands.box(lease!.id)) === undefined ? true : undefined
  )
  await eventually(`hand pod ${lease!.pod_name} to be deleted`, turnTimeoutMs, async () =>
    (await cluster.pod(lease!.pod_name)) === undefined ? true : undefined
  )
  const ready = await eventually('the default hand pool to refill', turnTimeoutMs, async () => {
    const boxes = await hands.boxes('ready')
    return boxes.length === 1 ? boxes : undefined
  })
  expect(ready[0]!.id).not.toBe(lease!.id)
  const [row] = await db`select count(*)::int as count from hand_boxes where id = ${lease!.id}`
  expect(row.count).toBe(0)
}, 3 * turnTimeoutMs + EXPIRY_TIMEOUT_MS)
