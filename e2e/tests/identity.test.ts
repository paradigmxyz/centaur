// Who a Slack turn runs as. slackbotv2 resolves the sender's Slack profile into
// the requester context the model sees, and api-rs binds the sender to the
// sandbox's proxy in iron-control as its requester, so credentials act for the
// person who asked rather than whoever started the thread. A Slack Connect
// partner's turn binds no requester, and iron-control never records their
// email.
import { SQL } from 'bun'
import { expect, test } from 'bun:test'
import { randomUUID } from 'node:crypto'
import { BOT, CHANNEL, SSO_USER } from '../fakes/slack-fixture'
import {
  EXTERNAL_USER,
  TEAM,
  USER,
  USER_B,
  ironControl,
  model,
  releaseSandboxesAfterAll,
  slack,
  turnTimeoutMs,
  type SlackUser
} from '../lib'

releaseSandboxesAfterAll()

/** The requester iron-control should bind for a home-workspace user. */
function requester(user: SlackUser) {
  return { slackUserId: user.id, slackTeamId: TEAM.id, slackEmail: user.email }
}

test.concurrent('a mention runs as the Slack user who sent it', async () => {
  const thread = await slack.mention('--codex Who am I?', model.says('Hello.'))
  const turn = await thread.nextTurn()

  const message = turn.request?.userMessage
  expect(message).toContain(`Slack user ID: ${USER.id}`)
  expect(message).toContain(`GitHub handle from Slack profile: @${USER.github}`)
  expect(message).toContain(`Prompted by: @${USER.github}`)
  const proxy = await ironControl.proxy(turn.sandbox.id)
  expect(proxy.principal).toMatchObject({ kind: 'slack_channel', name: 'Slack Channel #centaur-e2e' })
  expect(proxy.requester).toMatchObject(requester(USER))
}, 2 * turnTimeoutMs)

test.concurrent('a reply from another user runs as that user', async () => {
  const thread = await slack.mention('--codex Start this.', model.says('Started.'))
  const first = await thread.nextTurn()
  await thread.mention('Now I will take it from here.', model.says('Continuing.'), { as: USER_B })
  const second = await thread.nextTurn()

  // USER_B has no GitHub handle on their profile, so attribution falls back
  // to their Slack display name.
  const message = second.request?.userMessage
  expect(message).toContain(`Slack user ID: ${USER_B.id}`)
  expect(message).toContain('GitHub handle from Slack profile: unavailable')
  expect(message).toContain(`Prompted by: ${USER_B.displayName}`)
  expect(message).not.toContain(`@${USER.github}`)
  expect(second.sandbox.id).toBe(first.sandbox.id)
  expect((await ironControl.proxy(second.sandbox.id)).requester).toMatchObject(requester(USER_B))
}, 3 * turnTimeoutMs)

test.concurrent('a reply from a Slack Connect partner runs without a requester', async () => {
  const thread = await slack.mention('--codex Start this.', model.says('Started.'))
  const first = await thread.nextTurn()
  expect((await ironControl.proxy(first.sandbox.id)).requester).toMatchObject(requester(USER))

  await thread.mention('Adding our side.', model.says('Noted.'), { as: EXTERNAL_USER })
  const second = await thread.nextTurn()

  expect(second.request?.userMessage).toContain(`Slack user ID: ${EXTERNAL_USER.id}`)
  expect(second.sandbox.id).toBe(first.sandbox.id)
  expect((await ironControl.proxy(second.sandbox.id)).requester).toBeNull()
  expect((await ironControl.slackUser(EXTERNAL_USER))?.slackEmail ?? null).toBeNull()
}, 3 * turnTimeoutMs)

test('an SSO user gets their owner-only credential on the first linked turn of a warm DM', async () => {
  const url = process.env.E2E_IRON_CONTROL_DATABASE_URL
  if (!url) throw new Error('E2E_IRON_CONTROL_DATABASE_URL is required')
  const db = new SQL(url)
  const nonce = randomUUID()
  const foreignId = `e2e-sso-${nonce}`
  const fixtureEmail = `${nonce}@example.com`
  const consoleApi = ironControl.api
  let secretId: string | undefined
  let ownerId: number | undefined
  let appId: number | undefined
  try {
    const thread = await slack.dm('--codex Start this thread.', model.says('Started.'), { as: SSO_USER })
    const first = await thread.nextTurn()
    expect(first.reply).toBe('Started.')

    // Verified IdP email and an existing OAuth connection as the Console would store them.
    const [owner] = await db`
      insert into users (email, status, created_at, updated_at)
      values (${fixtureEmail}, 'active', now(), now()) returning id`
    ownerId = owner.id
    await db`
      insert into user_identities (user_id, provider, subject, email, email_verified, created_at, updated_at)
      values (${ownerId}, 'okta', ${nonce}, ${SSO_USER.email}, true, now(), now())`
    await db`
      insert into slack_bot_channels (team_id, channel_id, bot_user_id, name, created_at, updated_at)
      values (${TEAM.id}, ${CHANNEL.id}, ${BOT.userId}, ${CHANNEL.name}, now(), now())
      on conflict (team_id, channel_id) do nothing`
    const [app] = await db`
      insert into oauth_apps (slug, provider, owner_only, client_id, client_secret, created_by_id, created_at, updated_at)
      values (${foreignId}, 'custom', true, 'fixture', 'fixture', ${ownerId}, now(), now()) returning id`
    appId = app.id
    const [credential] = await db`
      insert into broker_credentials (oauth_app_id, token_endpoint, provider_email, created_by_id, created_at, updated_at)
      values (${appId}, 'https://idp.example/token', 'personal@example.net', ${ownerId}, now(), now()) returning id`
    const { data } = await consoleApi.ok('PUT', `/api/v1/static_secrets/${foreignId}`, {
      data: {
        inject_config: { header: 'X-E2E-Credential' },
        source: { source_type: 'control_plane', secret: nonce, config: {} },
        rules: [{ host: 'api.openai.com', paths: ['/_e2e/echo/*'] }]
      }
    })
    secretId = data.id
    await db`update static_secrets set broker_credential_id = ${credential.id} where foreign_id = ${foreignId}`

    // The model's first tool call on this turn should see the grant immediately.
    await thread.mention('Check my connection.', model.runs(
      `curl -fsS https://api.openai.com/_e2e/echo/${nonce}`,
      'Checked.'
    ), { as: SSO_USER })
    const linked = await thread.nextTurn()
    expect(linked.reply).toBe('Checked.')
    expect(linked.sandbox.id).toBe(first.sandbox.id)
    expect(await model.echoes(nonce)).toEqual([nonce])

    const [actor] = await db`
      select l.source, p.console_user_id = l.user_id as linked
      from user_surface_links l join principals p on p.slack_user_id = l.subject and p.slack_team_id = l.team_id
      where l.provider = 'slack' and l.subject = ${SSO_USER.id} and p.kind = 'slack_dm'`
    expect(actor).toMatchObject({ source: 'verified_email_match', linked: true })
  } finally {
    if (secretId) await consoleApi.ok('DELETE', `/api/v1/static_secrets/${secretId}`)
    if (appId) {
      await db`delete from broker_credentials where oauth_app_id = ${appId}`
      await db`delete from oauth_apps where id = ${appId}`
    }
    if (ownerId) {
      await db`update principals set console_user_id = null where console_user_id = ${ownerId}`
      await db`delete from user_identities where user_id = ${ownerId}`
      await db`delete from users where id = ${ownerId}`
    }
    await db.close()
  }
}, 3 * turnTimeoutMs)
