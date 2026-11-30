<script>
  /** Says the picture under it is an HDR one, and whether this screen shows it. */
  import { hdrScreen } from '$lib/hdrscreen.svelte.js';
  import { t } from '$lib/i18n.svelte.js';
</script>

<span class="hdr-tag">
  {t('hdr.label')}{#if !hdrScreen()}<small>{t('hdr.offScreen')}</small>{/if}
</span>

<style lang="scss">
  /* Under the 100 % button, clear of the histogram on a narrow screen. */
  .hdr-tag {
    position: absolute; top: 46px; right: 10px; z-index: 2; padding: 2px 8px;
    border: 1px solid var(--color-accent); border-radius: 999px;
    background: rgb(8 9 11 / 72%); color: #fff; font-size: 11.5px; font-weight: 600;
    letter-spacing: .04em; pointer-events: none;
    small { margin-left: 6px; font-size: 11px; font-weight: 400; letter-spacing: 0; opacity: .8; }
  }
</style>
