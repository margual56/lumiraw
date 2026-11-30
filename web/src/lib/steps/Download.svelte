<script>
  import GuideLink from '$lib/components/GuideLink.svelte';
  import Viewer from '$lib/components/Viewer.svelte';
  import Slider from '$lib/components/Slider.svelte';
  import ColourOut from '$lib/components/ColourOut.svelte';
  import Section from '$lib/components/Section.svelte';
  import { app, exportSpace, exportsCmyk, exportsHdr, exportsP3, setSpace } from '$lib/state.svelte.js';
  import { MediaQuery } from 'svelte/reactivity';
  import { NAME } from '$lib/brand.js';
  import { t, n, localized } from '$lib/i18n.svelte.js';
  import { lookLabel, formatLabel, stageText, errorText, saveFile } from '$lib/format.js';
  import { goto } from '$app/navigation';
  import { exportOnce } from '$lib/api.js';
  import { exportRoll } from '$lib/roll.svelte.js';
  import { handOff } from '$lib/slice.js';

  let format = $state('jpeg');
  let quality = $state(92);
  // The long edge: one of SIZES, or 'other' and the one typed.
  let size = $state('');
  let typed = $state(null);
  const valid = $derived(size !== 'other' || (Number.isInteger(typed) && typed >= LEAST));
  const maxSize = $derived(size === 'other' ? typed : Number(size) || null);
  let working = $state(false);

  const lossy = $derived(['jpeg', 'webp'].includes(chosen));

  // WebP is encoded by the browser, and not every engine can (WebKit, which
  // the desktop app runs in on Linux, cannot): offered only where it works.
  const webp = typeof document !== 'undefined'
    && document.createElement('canvas').toDataURL('image/webp').startsWith('data:image/webp');
  // CMYK goes into JPEG and TIFF only, HDR into those and 16-bit PNG. The
  // format chosen is kept as it was made; while the space rules it out, the
  // first format that can is used.
  const cmyk = $derived(exportsCmyk());
  const hdr = $derived(exportsHdr());
  const formats = $derived((app.info?.formats ?? [])
    .filter((f) => (f.id !== 'webp' || webp) && (!exportsP3() || f.p3)
      && (!cmyk || f.cmyk) && (!hdr || f.hdr)));
  // Whether this screen shows what HDR adds: it changes with the window's screen.
  const screen = new MediaQuery('(dynamic-range: high)');
  const chosen = $derived(formats.some((f) => f.id === format) ? format : formats[0]?.id);
  // The grade is the one thing on this step's picture that is easy to have
  // forgotten, so it is named, when there is one.
  const graded = $derived(app.settings.look
    ? t('download.graded', { name: lookLabel(app.settings.look) }) : '');

  // 1080 is what Instagram and most feeds show a picture at; anything larger
  // is resized again on their side, and less kindly.
  const SIZES = ['', '4000', '2560', '1600', '1080'];
  const LEAST = 16;

  const kept = $derived(app.roll.filter((item) => item.keep).length);
  let batch = $state(null);      // { text, progress } while the roll exports

  /** Every photograph marked in the filmstrip, developed with its own
   *  settings (or the current grade, if never opened), in one zip. */
  async function downloadRoll() {
    working = true;
    app.busy = true;
    app.exportState = '';
    const started = performance.now();
    try {
      const { blob, count, failed } = await exportRoll({
        format: chosen, quality, max_size: maxSize, space: exportSpace(),
        onstatus: (text, progress) => (batch = { text, progress }),
      });
      const first = (app.roll.find((item) => item.keep)?.name ?? NAME).replace(/\.[^.]+$/, '');
      saveFile(blob, `${first}_and_${count - 1}_more.zip`);
      app.exportState = t('roll.saved', {
        count, size: n(blob.size / 1e6, 1), seconds: n((performance.now() - started) / 1000, 0),
      }) + (failed.length ? `\n${t('roll.failed')}\n${failed.join('\n')}` : '');
    } catch (err) {
      app.exportState = errorText(err);
    } finally {
      working = false;
      app.busy = false;
      batch = null;
    }
  }

  /** Develop the photograph as set here and take it to the slicing page. In
   *  the format chosen when the browser can read it back, losslessly when
   *  not (16-bit PNG and TIFF are not pictures a canvas can open). */
  async function slice() {
    working = true;
    app.exportState = '';
    app.job = { progress: 0, stage: 'starting', stage_params: {}, elapsed: 0 };
    const started = performance.now();
    try {
      const readable = ['jpeg', 'png8', 'webp'].includes(format);
      const { blob, filename, captured } = await exportOnce({
        settings: app.settings,
        format: readable ? format : 'png8',
        quality,
        max_size: maxSize,
        original_name: app.info.original_name,
      }, (progress, stage) => {
        app.job = { progress, stage, stage_params: {},
                    elapsed: (performance.now() - started) / 1000 };
      });
      handOff({ blob, name: filename || app.info.original_name, captured });
      await goto(localized('/slice'));
    } catch (err) {
      app.exportState = errorText(err);
    } finally {
      working = false;
      app.job = null;
    }
  }

  async function download() {
    working = true;
    app.exportState = '';
    app.job = { progress: 0, stage: 'starting', stage_params: {}, elapsed: 0 };
    const started = performance.now();
    const elapsed = () => (performance.now() - started) / 1000;
    try {
      const { blob, filename } = await exportOnce({
        settings: app.settings,
        format: chosen,
        quality,
        max_size: maxSize,
        original_name: app.info.original_name,
        space: exportSpace(),
      }, (progress, stage) => {
        app.job = { progress, stage, stage_params: {}, elapsed: elapsed() };
      });
      const name = filename || `${NAME.toLowerCase()}.png`;
      saveFile(blob, name);
      app.exportState = t('download.saved', {
        name, size: n(blob.size / 1e6, 1), seconds: n(elapsed(), 0),
      });
    } catch (err) {
      app.exportState = errorText(err);
    } finally {
      working = false;
      app.job = null;
    }
  }
</script>

<div class="stage">
  <Viewer src={app.output.image} busy={app.busy} />
  <aside>
    <h2>{t('download.title')}<GuideLink /></h2>

    <div class="field">
      <label for="format">{t('download.format')}</label>
      <select id="format" value={chosen} onchange={(e) => (format = e.currentTarget.value)}>
        {#each formats as option}
          <option value={option.id}>{formatLabel(hdr && option.id === 'tiff' ? 'tiffFloat' : option.id)}</option>
        {/each}
      </select>
    </div>

    <label class="check">
      <input type="checkbox" checked={hdr}
             onchange={(e) => setSpace(e.currentTarget.checked ? 'hdr' : 'srgb')} />
      <span>{t('hdr.label')}<em>{t('hdr.hint')}</em></span>
    </label>
    {#if hdr}
      <p class="hint small">{t(`hdr.in.${chosen}`)}</p>
      {#if app.colour.proof}<p class="hint small">{t('hdr.proofed')}</p>
      {:else if !screen.current}<p class="hint small">{t('hdr.screen')}</p>{/if}
    {/if}

    {#if lossy}
      <Slider label={t('download.quality')} bind:value={quality}
              min={60} max={100} step={1} format={(v) => String(v)} />
    {/if}

    <div class="field">
      <label for="maxsize">{t('download.longEdge')}</label>
      <select id="maxsize" bind:value={size}>
        {#each SIZES as px}
          <option value={px}>
            {px ? t('download.px', { size: n(Number(px), 0) }) : t('download.full')}
          </option>
        {/each}
        <option value="other">{t('download.other')}</option>
      </select>
    </div>
    {#if size === 'other'}
      <div class="field">
        <label for="typedsize">{t('download.otherSize')}</label>
        <input id="typedsize" type="number" inputmode="numeric" min={LEAST} step="1"
               placeholder="2048" bind:value={typed} />
      </div>
      <p class="hint small">{t('download.otherHint')}</p>
    {/if}

    <!-- Print colour and slicing, which most downloads never need. The dot
         says when something in here is changing the download or the view. -->
    <div class="advanced">
      <Section title={t('download.advanced')} group="download"
               edited={cmyk || app.colour.proof}>
        <ColourOut />
        <button class="ghost roll" onclick={slice} disabled={working || !valid}>{t('slice.fromDevelop')}</button>
        <p class="hint small">{t('slice.fromDevelopHint')}</p>
      </Section>
    </div>

    {#if graded}<p class="lede">{graded}</p>{/if}
    <button class="go" onclick={download} disabled={working || !valid}>
      {working ? t('download.working') : t('download.button')}
    </button>

    {#if app.roll.length > 1}
      <button class="ghost roll" onclick={downloadRoll} disabled={working || !kept || !valid}>
        {t('roll.button', { count: kept })}
      </button>
      <p class="hint small">{t('roll.explain')}</p>
    {/if}

    {#if batch}
      <div class="job">
        <div class="track"><div class="fill" style:width={`${batch.progress * 100}%`}></div></div>
        <div class="row"><span>{batch.text}</span><span>{n(batch.progress * 100, 0)} %</span></div>
      </div>
    {/if}

    {#if app.job}
      <div class="job">
        <div class="track"><div class="fill" style:width={`${app.job.progress * 100}%`}></div></div>
        <div class="row">
          <span>{stageText(app.job.stage, app.job.stage_params)}</span>
          <span>{n(app.job.progress * 100, 0)} % · {n(app.job.elapsed, 0)} s</span>
        </div>
      </div>
    {/if}

    <em class="hint result">{app.exportState}</em>
  </aside>
</div>

<style lang="scss">
  @use '../../styles/type' as *;
  @use '../../styles/breakpoints' as *;
  .job { margin-top: 14px; }
  /* The one thing this step is for, as wide as the thumb that presses it. */
  .go { @include phone { width: 100%; min-height: 48px; } }
  .roll { margin-top: 8px; width: 100%; }
  .advanced { margin: 4px 0 14px; }
  .small { display: block; margin-top: 4px; @include small(11.5px); }
  input[type='number'] {
    display: block; width: 100%; margin-top: 6px; padding: 9px 11px; border-radius: 8px;
    border: 1px solid var(--color-line); background: var(--color-panel-2);
    color: var(--color-ink); font: inherit; font-size: 14px;
  }
  .hint { white-space: pre-line; }
  .track {
    height: 5px; border-radius: 3px; background: var(--color-panel-2); overflow: hidden;
    .fill { height: 100%; background: var(--color-accent); transition: width .3s ease-out; }
  }
  .row {
    display: flex; justify-content: space-between; gap: 10px; margin-top: 6px;
    @include small(11.5px); color: var(--color-muted); font-variant-numeric: tabular-nums;
    /* The stage name can be long in either language; the elapsed time beside
       it must not be pushed off the end. */
    span:first-child { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  }
</style>
