// A nanocode turn can check out a hand, a single-use Linux box from api-rs's
// warm pool, run a command on it as the thread's channel principal, and end the
// turn. The hand belongs to that turn only: the lease is a durable hand_boxes
// row while it runs, the model sees the checkout and command results as tool
// outputs, a credential granted to the channel principal is injected by the
// hand's own iron-proxy sidecar, and turn end deletes the pod and row so the
// pool can refill. A second turn in the same thread gets a new hand.
import { afterAll, expect, test } from 'bun:test'
import { randomUUID } from 'node:crypto'
import {
  CHANNEL,
  USER,
  cluster,
  db,
  eventually,
  hands,
  ironControl,
  model,
  releaseSandboxesAfterAll,
  slack,
  turnTimeoutMs,
  type SlackUser
} from '../lib'

releaseSandboxesAfterAll()

const consoleApi = ironControl.api
// The fake model server serves the echo path on the provider hosts.
const ECHO_HOST = 'api.openai.com'
// Marks the secrets this file creates, so they can be found and removed.
const LABELS = { e2e: 'hands' }

async function removeSwappedSecrets(): Promise<void> {
  const { data } = await consoleApi.ok('GET', '/api/v1/static_secrets?labels[e2e]=hands&limit=200')
  for (const secret of data) await consoleApi.ok('DELETE', `/api/v1/static_secrets/${secret.id}`)
}

afterAll(removeSwappedSecrets)

/** The Console id of the principal a Slack user's turn is bound to as requester. */
async function requesterPrincipalId(user: SlackUser): Promise<string> {
  const principal = await eventually(`the requester principal of ${user.id}`, turnTimeoutMs, async () =>
    ironControl.slackUser(user)
  )
  const { data } = await consoleApi.ok('GET', `/api/v1/principals/lookup/${encodeURIComponent(principal.foreignId)}`)
  return data.id
}

test('a nanocode turn checks out a hand, runs a command on it, and turn end releases it', async () => {
  await removeSwappedSecrets()
  // A first turn creates the conversation's session and channel principal, so
  // the credential below can be granted before the hand turn starts.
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
  const requesterId = await requesterPrincipalId(USER)
  const { data: grant } = await consoleApi.ok('POST', '/api/v1/grants', {
    data: { principal_id: principalId, static_secret_id: secret.id }
  })

  // Checkout, then exactly one credentialed shell command whose cell runs on the
  // hand. The command is held back briefly so the test can observe the live
  // lease; when the turn ends its hand is deleted. The command does not retry: a
  // hand is usable as soon as checkout returns it.
  const script = model.sequence(
    [
      { tool: 'centaur_hand_checkout' },
      {
        run: [
          `printf 'hand-marker=${marker}\\n'`,
          `curl -fsS https://${ECHO_HOST}/_e2e/echo/${echo}`
        ].join('\n'),
        delayMs: 15_000
      }
    ],
    'Turn done.'
  )

  await thread.mention('Check out a hand and run a command on it.', script)
  const running = thread.nextBrainTurn()
  // Observe the lease while the command step is still held back; a failure in
  // the turn must not surface as an unhandled rejection while we poll.
  running.catch(() => {})
  const lease = await eventually(`a hand leased to ${thread.key}`, turnTimeoutMs, () => hands.lease(thread))

  expect(lease.state).toBe('leased')
  expect(lease.size).toBe('default')
  expect(lease.lease_id).toStartWith('hls_')
  expect(lease.principal).toBe(principalId)
  expect(lease.requester).toBe(requesterId)
  expect(lease.pod_ip).toBeTruthy()
  const leasedPod = await cluster.pod(lease.pod_name)
  expect(leasedPod?.labels['centaur.ai/workload']).toBe('hand')
  expect(leasedPod?.labels['centaur.ai/hand-id']).toBe(lease.id)

  const turn = await running
  expect(turn.reply).toBe('Turn done.')
  expect(turn.execution.status).toBe('completed')

  // The model received the checkout description and the command's output.
  const outputs = await model.toolOutputs(script)
  expect(outputs.some(output => output.includes(`Hand \`${lease.id}\` is checked out`))).toBe(true)
  expect(outputs.some(output => output.includes(marker))).toBe(true)

  // The one command went out through the hand's sidecar proxy, which
  // substituted the channel principal's granted credential. There is exactly
  // one request, and it carried exactly the expected credential.
  const echoes = await eventually(`the hand's one proxied request`, turnTimeoutMs, async () => {
    const seen = await model.echoes(echo)
    return seen.length === 1 ? seen : undefined
  })
  expect(echoes).toEqual([credential])

  // Turn end deletes the pod and the durable row.
  await eventually(`hand pod ${lease.pod_name} to be deleted`, turnTimeoutMs, async () =>
    (await cluster.pod(lease.pod_name)) === undefined ? true : undefined
  )
  await eventually(`hand lease ${lease.lease_id} to be released`, turnTimeoutMs, async () =>
    (await hands.lease(thread)) === undefined ? true : undefined
  )

  // The pool replaced the leased hand with one new ready default-size hand.
  const ready = await eventually('the default hand pool to refill', turnTimeoutMs, async () => {
    const boxes = await hands.boxes('ready')
    return boxes.length === 1 ? boxes : undefined
  })
  expect(ready[0]!.id).not.toBe(lease.id)

  const [row] = await db`select count(*)::int as count from hand_boxes where id = ${lease.id}`
  expect(row.count).toBe(0)

  await consoleApi.ok('DELETE', `/api/v1/grants/${grant.id}`)
}, 2 * turnTimeoutMs)

test('a second turn in the same thread gets a new hand', async () => {
  // The first turn checks out a hand and stays in flight long enough to observe
  // it. When the turn ends, the hand is released.
  const firstScript = model.sequence([{ tool: 'centaur_hand_checkout' }], 'Hand checked out.', { delayMs: 15_000 })
  const thread = await slack.mention('--nanocode Check out a hand.', firstScript)
  const firstRunning = thread.nextBrainTurn()
  firstRunning.catch(() => {})
  const first = await eventually(`the first hand leased to ${thread.key}`, turnTimeoutMs, () =>
    hands.lease(thread)
  )
  const firstTurn = await firstRunning
  expect(firstTurn.reply).toBe('Hand checked out.')
  expect(firstTurn.execution.status).toBe('completed')
  await eventually(`the first hand ${first.id} to be released`, turnTimeoutMs, async () =>
    (await hands.box(first.id)) === undefined ? true : undefined
  )
  await eventually(`the first hand pod ${first.pod_name} to be deleted`, turnTimeoutMs, async () =>
    (await cluster.pod(first.pod_name)) === undefined ? true : undefined
  )

  // A later turn in the same thread checks out again: the previous hand is gone,
  // so the lease API gives it a different machine.
  const secondScript = model.sequence([{ tool: 'centaur_hand_checkout' }], 'Second hand checked out.', {
    delayMs: 15_000
  })
  await thread.mention('Now check out a hand for this turn.', secondScript)
  const secondRunning = thread.nextBrainTurn()
  secondRunning.catch(() => {})
  const second = await eventually(`a new hand leased to ${thread.key}`, turnTimeoutMs, async () => {
    const lease = await hands.lease(thread)
    return lease && lease.id !== first.id ? lease : undefined
  })
  expect(second.id).not.toBe(first.id)
  expect(second.lease_id).not.toBe(first.lease_id)

  const secondTurn = await secondRunning
  expect(secondTurn.reply).toBe('Second hand checked out.')
  expect(secondTurn.execution.status).toBe('completed')
  await eventually(`the second hand lease to be released`, turnTimeoutMs, async () =>
    (await hands.lease(thread)) === undefined ? true : undefined
  )
}, 3 * turnTimeoutMs)
