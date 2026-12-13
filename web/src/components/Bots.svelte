<!-- Settings → My bots: accounts of programs the user runs, each with a token, the apps it may use and the folders opened to it. -->
<script lang="ts">
  import Dialog from './Dialog.svelte';
  import FolderPicker from './FolderPicker.svelte';
  import Icon from './Icon.svelte';
  import { api, type AppPasswordAccess, type Bot, type FileNode } from '../lib/api';
  import { formatBytes, formatDate } from '../lib/format';
  import { errorText, locale, t } from '../lib/i18n';
  import { href } from '../lib/router.svelte';

  type Access = Record<string, AppPasswordAccess | ''>;
  interface BotApp {
    id: string;
    name: string;
    /** What it may be given: a folder, and to change things there. */
    folders: boolean;
    write: boolean;
  }

  let bots = $state<Bot[]>([]);
  let max = $state(0);
  /** Apps a bot can use: those served under `/app/`, and the files over WebDAV. */
  let apps = $state<BotApp[]>([]);
  let error = $state('');

  let username = $state('');
  let access = $state<Access>({});
  /** The bot whose apps are being changed, and the choice so far. */
  let editing = $state<string | null>(null);
  let editedAccess = $state<Access>({});
  /** The token just issued; shown until the user closes it. */
  let issued = $state<{ username: string; token: string } | null>(null);
  let copied = $state(false);
  let tokenInput = $state<HTMLInputElement>();
  let deleting = $state<Bot | null>(null);
  /** The folder being opened to a bot: in which app, and how. */
  let opening = $state<{ bot: Bot; app: string; write: boolean } | null>(null);
  /** The root folder of the user while they choose one. */
  let pickFrom = $state<string | null>(null);

  const appName = (id: string) => apps.find((app) => app.id === id)?.name ?? id;
  const toScopes = (access: Access) =>
    Object.entries(access)
      .filter(([, level]) => level)
      .map(([app, level]) => ({ app, access: level as AppPasswordAccess }));

  async function load() {
    try {
      const [list, all] = await Promise.all([api.bots(), api.apps()]);
      ({ bots, max } = list);
      apps = all.apps
        .filter((app) => app.ui?.entry.startsWith('/app/'))
        .map((app) => ({
          id: app.id,
          name: app.name[locale] ?? app.name.en ?? app.id,
          folders: ['folder', 'all'].includes(app.permissions?.files ?? 'none'),
          write: app.permissions?.files_write ?? false,
        }));
      apps = [{ id: 'files', name: t.botWebdav, folders: true, write: true }, ...apps];
    } catch (e) {
      error = errorText(e);
    }
  }

  async function run(action: () => Promise<unknown>) {
    try {
      await action();
      error = '';
    } catch (e) {
      error = errorText(e);
    }
    await load();
  }

  function create(event: SubmitEvent) {
    event.preventDefault();
    run(async () => {
      const name = username.trim().toLowerCase();
      const bot = await api.createBot(name.endsWith('_bot') ? name : `${name}_bot`, toScopes(access));
      issued = { username: bot.username, token: bot.token };
      username = '';
      // Not `{}`: a select whose value becomes undefined shows nothing.
      access = Object.fromEntries(apps.map((app) => [app.id, '']));
    });
  }

  function edit(bot: Bot) {
    editing = bot.id;
    editedAccess = Object.fromEntries(bot.scopes.map((scope) => [scope.app, scope.access]));
  }

  function saveAccess(bot: Bot) {
    run(async () => {
      await api.updateBot(bot.id, { scopes: toScopes(editedAccess) });
      editing = null;
    });
  }

  /** The bot's apps that can be given a folder. */
  const folderApps = (bot: Bot) => apps.filter((app) => app.folders && bot.scopes.some((s) => s.app === app.id));

  async function pickFolder() {
    try {
      pickFrom = (await api.root()).id;
    } catch (e) {
      error = errorText(e);
    }
  }

  function openFolder(folder: FileNode) {
    if (!opening) return;
    const { bot, app, write } = opening;
    const allowed = apps.find((a) => a.id === app)?.write ?? false;
    opening = null;
    pickFrom = null;
    run(() => api.grantBot(bot.id, { app_id: app, node_id: folder.id, write: write && allowed }));
  }

  function renewToken(bot: Bot) {
    if (!confirm(t.botRenewConfirm(bot.username))) return;
    run(async () => {
      const { token } = await api.renewBotToken(bot.id);
      issued = { username: bot.username, token };
    });
  }

  function remove(bot: Bot, data: 'trash' | 'delete') {
    deleting = null;
    run(() => api.deleteBot(bot.id, data));
  }

  async function copy() {
    if (!issued) return;
    try {
      // The clipboard API exists only on HTTPS and localhost.
      await navigator.clipboard.writeText(issued.token);
    } catch {
      tokenInput?.select();
      document.execCommand('copy');
    }
    copied = true;
    setTimeout(() => (copied = false), 1500);
  }

  load();
</script>

{#snippet appChoice(choice: Access)}
  {#each apps as app (app.id)}
    <label class="scope">
      <span>{app.name}</span>
      <select bind:value={choice[app.id]}>
        <option value="">{t.appPasswordNoAccess}</option>
        <option value="read">{t.accessRead}</option>
        <option value="write">{t.accessWrite}</option>
      </select>
    </label>
  {/each}
{/snippet}

{#if max > 0 || bots.length > 0}
  <section class="card">
    <h2>{t.bots}</h2>
    <p class="muted small">{t.botsHint}</p>
    {#if error}<p class="error small">{error}</p>{/if}

    {#if issued}
      <div class="issued">
        <p class="small">{t.botTokenIssued(issued.username)}</p>
        <div class="row">
          <input bind:this={tokenInput} readonly value={issued.token} onfocus={() => tokenInput?.select()} />
          <button type="button" onclick={copy}>{copied ? t.appPasswordCopied : t.copy}</button>
        </div>
        <button type="button" onclick={() => (issued = null)}>{t.done}</button>
      </div>
    {/if}

    {#if bots.length > 0}
      <ul>
        {#each bots as bot (bot.id)}
          <li>
            <span class="name">{bot.username}{#if bot.disabled}<span class="error small"> · {t.botDisabled}</span>{/if}</span>
            <span class="muted small">
              {bot.scopes
                .map((s) => `${appName(s.app)}: ${s.access === 'write' ? t.accessWrite : t.accessRead}`)
                .join(', ') || t.botNoApps}
            </span>
            <span class="muted small">
              {bot.last_used_at ? t.appPasswordUsed(formatDate(bot.last_used_at, locale)) : t.appPasswordNeverUsed}
              {#if bot.data}· <a href={href(`/files/${bot.data.folder_id}`)}>{t.botData(formatBytes(bot.data.size))}</a>{/if}
            </span>
            {#each bot.grants as grant (grant.id)}
              <span class="grant small">
                <Icon name="folder" />
                <a class="name" href={href(`/files/${grant.node.id}`)}>{grant.node.name}</a>
                <span class="muted">{appName(grant.app_id)}: {grant.write ? t.accessWrite : t.accessRead}</span>
                <button type="button" class="small" onclick={() => run(() => api.revokeBotGrant(bot.id, grant.id))}>
                  {t.revoke}
                </button>
              </span>
            {/each}
            {#if editing === bot.id}
              {@render appChoice(editedAccess)}
              <div class="row">
                <button type="button" class="primary" onclick={() => saveAccess(bot)}>{t.save}</button>
                <button type="button" onclick={() => (editing = null)}>{t.cancel}</button>
              </div>
            {:else}
              <div class="row">
                <button type="button" class="small" onclick={() => edit(bot)}>{t.botApps}</button>
                {#if folderApps(bot).length > 0}
                  <button
                    type="button"
                    class="small"
                    onclick={() => (opening = { bot, app: folderApps(bot)[0].id, write: false })}>{t.botFolders}</button
                  >
                {/if}
                <button type="button" class="small" onclick={() => renewToken(bot)}>{t.botRenew}</button>
                <button type="button" class="small danger" onclick={() => (deleting = bot)}>{t.delete}</button>
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}

    {#if bots.length < max}
      <form onsubmit={create}>
        <h3>{t.botNew}</h3>
        <label>{t.username}<input bind:value={username} placeholder="helper_bot" maxlength="32" required /></label>
        <p class="muted small">{t.botNameHint}</p>
        {@render appChoice(access)}
        <button type="submit" class="primary">{t.create}</button>
      </form>
    {:else}
      <p class="muted small">{t.botLimit(max)}</p>
    {/if}
  </section>
{/if}

{#if opening && pickFrom}
  <FolderPicker
    title={t.botFolderTitle(opening.bot.username)}
    startId={pickFrom}
    exclude={[]}
    onchoose={openFolder}
    onclose={() => (pickFrom = null)}
  />
{:else if opening}
  {@const choice = opening}
  <Dialog title={t.botFolderTitle(choice.bot.username)} onclose={() => (opening = null)}>
    <div class="opening">
      <p class="muted small">{t.botFoldersHint}</p>
      <select bind:value={opening.app}>
        {#each folderApps(choice.bot) as app (app.id)}
          <option value={app.id}>{app.name}</option>
        {/each}
      </select>
      <select bind:value={opening.write}>
        <option value={false}>{t.accessRead}</option>
        {#if apps.find((app) => app.id === choice.app)?.write}
          <option value={true}>{t.accessWrite}</option>
        {/if}
      </select>
      <button type="button" class="primary" onclick={pickFolder}>{t.botFolderChoose}</button>
    </div>
  </Dialog>
{/if}

{#if deleting}
  {@const bot = deleting}
  <Dialog title={t.botDeleteTitle(bot.username)} onclose={() => (deleting = null)}>
    <p>{t.botDeleteText}</p>
    {#if bot.data}
      <p>
        {t.botDeleteData(formatBytes(bot.data.size))}
        <a href={href(`/files/${bot.data.folder_id}`)} target="_blank">{bot.data.path}</a>
      </p>
      <div class="row">
        <button type="button" class="primary" onclick={() => remove(bot, 'trash')}>{t.botDataToTrash}</button>
        <button type="button" class="danger" onclick={() => remove(bot, 'delete')}>{t.botDataForGood}</button>
      </div>
    {:else}
      <p class="muted small">{t.botDeleteNoData}</p>
      <button type="button" class="danger" onclick={() => remove(bot, 'trash')}>{t.delete}</button>
    {/if}
  </Dialog>
{/if}

<style>
  h2 {
    font-size: 1.05rem;
    margin: 0 0 8px;
  }
  h3 {
    font-size: 0.95rem;
    font-weight: 500;
    margin: 12px 0 4px;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  li {
    display: grid;
    gap: 4px;
    padding: 8px 0;
    border-bottom: 1px solid var(--border-soft);
  }
  .name {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  form {
    display: grid;
    gap: 8px;
  }
  form p {
    margin: 0;
  }
  form button {
    justify-self: start;
  }
  .scope {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .grant {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .grant .muted {
    flex: 1;
  }
  .opening {
    display: grid;
    gap: 8px;
  }
  .opening p {
    margin: 0;
  }
  .opening button {
    justify-self: start;
  }
  .issued {
    display: grid;
    gap: 6px;
    margin-bottom: 12px;
  }
  .issued > button {
    justify-self: start;
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .row input {
    flex: 1;
    min-width: 0;
    font-family: var(--mono);
  }
</style>
