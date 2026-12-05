<script>
  /** The roll, along the bottom: every raw dropped together. Folded, it is
   *  one line that steps through the photographs marked for export. */
  import { app, settingsKey } from '$lib/state.svelte.js';
  import { t } from '$lib/i18n.svelte.js';
  import { openAt, markedFrom, loadEdits } from '$lib/roll.svelte.js';
  import { edits, editsChanged, saveEdits, SUFFIX } from '$lib/edits.svelte.js';
  import { readStored } from '$lib/stored.js';

  const STORE = 'lumiraw.strip';

  const kept = $derived(app.roll.filter((item) => item.keep).length);
  const place = $derived(app.roll.slice(0, app.rollAt + 1).filter((item) => item.keep).length);
  const current = $derived(app.roll[app.rollAt]);
  const previous = $derived(markedFrom(-1));
  const next = $derived(markedFrom(1));

  let folded = $state(!!readStored(STORE).folded);
  let picker = $state();

  function fold(value) {
    folded = value;
    try {
      localStorage.setItem(STORE, JSON.stringify({ folded: value }));
    } catch {
      // Not kept: it folds for this visit only.
    }
  }

  function setAll(keep) {
    for (const item of app.roll) item.keep = keep;
  }

  // Any change to what the edits file holds: the settings, the marks, or
  // which photograph is open.
  $effect(() => {
    settingsKey();
    for (const item of app.roll) void item.keep;
    editsChanged();
  });

  async function picked(event) {
    const file = event.currentTarget.files?.[0];
    event.currentTarget.value = '';
    if (file) await loadEdits(file);
  }
</script>

{#if app.roll.length > 1 && folded}
  <section class="strip folded" aria-label={t('roll.title')}>
    <button type="button" class="step" disabled={previous < 0 || app.busy}
            onclick={() => openAt(previous)} title={t('roll.previous')}
            aria-label={t('roll.previous')}>‹</button>
    <button type="button" class="step" disabled={next < 0 || app.busy}
            onclick={() => openAt(next)} title={t('roll.next')}
            aria-label={t('roll.next')}>›</button>
    <span class="where">
      <span class="count">
        {current?.keep ? t('roll.place', { n: place, kept }) : t('roll.unmarked', { kept })}
      </span>
      <span class="name">{current?.name}</span>
      {#if edits.note}<span class="note">{edits.note}</span>{/if}
      {#if current}
        <label class="mark">
          <input type="checkbox" bind:checked={current.keep} />
          {t('roll.marked')}
        </label>
      {/if}
    </span>
    <button type="button" class="link" onclick={() => fold(false)}>{t('roll.unfold')}</button>
  </section>
{:else if app.roll.length > 1}
  <section class="strip" aria-label={t('roll.title')}>
    <div class="head">
      <span>{t('roll.count', { kept, total: app.roll.length })}</span>
      <button type="button" class="link" onclick={() => setAll(kept < app.roll.length)}>
        {kept < app.roll.length ? t('roll.all') : t('roll.none_kept')}
      </button>
      {#if edits.note}<span class="note">{edits.note}</span>{/if}
      <span class="spacer"></span>
      {#if edits.name}
        <span class:error={edits.error} title={edits.error}>
          {edits.error ? t('edits.failed', { name: edits.name }) : t('edits.keeping', { name: edits.name })}
        </span>
      {:else}
        <button type="button" class="link" onclick={saveEdits} title={t('edits.save.why')}>
          {t('edits.save')}
        </button>
      {/if}
      <button type="button" class="link" onclick={() => picker.click()}>{t('edits.load')}</button>
      <input bind:this={picker} type="file" accept={`${SUFFIX},application/json`} hidden onchange={picked} />
      <button type="button" class="link" onclick={() => fold(true)}>{t('roll.fold')}</button>
    </div>
    <ol>
      {#each app.roll as item, i (item.key)}
        <li class:current={i === app.rollAt} class:skipped={!item.keep} class:failed={item.failed}>
          <button type="button" class="frame" title={item.name} onclick={() => openAt(i)}>
            {#if item.thumb}
              <img src={item.thumb} alt={item.name} />
            {:else}
              <span class="name">{item.name}</span>
            {/if}
            {#if item.settings}<span class="edited" title={t('roll.edited')}>●</span>{/if}
          </button>
          <label class="keep" title={t('roll.keep')}>
            <input type="checkbox" bind:checked={item.keep} />
          </label>
        </li>
      {/each}
    </ol>
  </section>
{/if}

<style lang="scss">
  @use '../../styles/type' as *;
  @use '../../styles/breakpoints' as *;

  .strip {
    border-top: 1px solid var(--color-line); background: var(--color-panel);
    padding: 6px 22px 8px;
    @include phone { padding: 6px 12px 8px; }
  }
  .head {
    display: flex; flex-wrap: wrap; gap: 4px 12px; align-items: baseline;
    @include small(12px); color: var(--color-muted); margin-bottom: 6px;
    .link {
      all: unset; cursor: pointer; color: var(--color-accent); @include small(12px);
      @include phone { padding: 8px 0; }
      &:hover { text-decoration: underline; }
    }
  }
  .spacer { flex: 1; }
  .note { color: var(--color-ink); }
  .error { color: #b04a4a; }
  .folded {
    display: flex; align-items: center; gap: 8px; padding-block: 4px;
    .where {
      flex: 1; min-width: 0; display: flex; gap: 12px; align-items: baseline; margin-left: 4px;
      @include small(12px); color: var(--color-muted);
    }
    .count { white-space: nowrap; }
    .name {
      color: var(--color-ink); overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
      @include phone { display: none; }
    }
    .mark {
      display: flex; gap: 4px; align-items: center; white-space: nowrap; cursor: pointer;
      input { margin: 0; accent-color: var(--color-accent); }
    }
    .step {
      all: unset; cursor: pointer; box-sizing: border-box; text-align: center;
      width: 40px; height: 32px; border-radius: 6px; font-size: 22px; line-height: 30px;
      border: 1px solid var(--color-line); color: var(--color-ink);
      &:hover:not(:disabled) { border-color: var(--color-accent); }
      &:disabled { opacity: .35; cursor: default; }
    }
    .link {
      all: unset; cursor: pointer; color: var(--color-accent); @include small(12px);
      &:hover { text-decoration: underline; }
    }
  }
  ol {
    display: flex; gap: 8px; margin: 0; padding: 0 0 4px; list-style: none;
    overflow-x: auto;
  }
  li { position: relative; flex: none; }
  .frame {
    all: unset; box-sizing: border-box; cursor: pointer; display: grid; place-items: center;
    width: 96px; height: 64px; border-radius: 6px; overflow: hidden;
    background: #000; border: 2px solid transparent;
    img { max-width: 100%; max-height: 100%; display: block; }
    .name { font-size: 10px; color: var(--color-muted); padding: 4px; word-break: break-all; }
    &:hover { border-color: var(--color-muted); }
  }
  .current .frame { border-color: var(--color-accent); }
  .skipped .frame { opacity: .4; }
  .failed .frame { border-color: #b04a4a; }
  .edited {
    position: absolute; left: 6px; top: 3px; font-size: 10px; color: var(--color-accent);
    text-shadow: 0 0 3px #000;
  }
  .keep {
    position: absolute; right: 4px; top: 3px; line-height: 0;
    input {
      margin: 0; accent-color: var(--color-accent); cursor: pointer;
      @include phone { width: 20px; height: 20px; }
    }
  }
</style>
