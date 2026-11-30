<script>
  /** Says over the picture whether it will be written in HDR. */
  import { exportsHdr } from '$lib/state.svelte.js';
  import { t } from '$lib/i18n.svelte.js';
</script>

<span class="hdr-state">{t(exportsHdr() ? 'hdr.enabled' : 'hdr.disabled')}</span>

<style lang="scss">
  @use '../../styles/breakpoints' as *;

  /* Under the 100 % button, clear of the histogram on a narrow screen. */
  .hdr-state {
    position: absolute; top: 46px; right: 12px; z-index: 2;
    color: #fff; font-size: 12px; text-shadow: 0 0 3px #000, 0 1px 2px #000;
    pointer-events: none;
    @include phone { top: 60px; }
  }
</style>
