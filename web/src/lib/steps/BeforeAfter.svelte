<script>
  import GuideLink from '$lib/components/GuideLink.svelte';
  import Compare from '$lib/components/Compare.svelte';
  import Rendering from '$lib/components/Rendering.svelte';
  import Toggles from '$lib/components/Toggles.svelte';
  import CaptureProfile from '$lib/components/CaptureProfile.svelte';
  import { app } from '$lib/state.svelte.js';
  import { t } from '$lib/i18n.svelte.js';
</script>

<div class="stage">
  <Compare before={app.wipe.before} after={app.wipe.after} hdr={app.wipe.hdr} busy={app.busy} />
  <aside>
    <h2>{t('compare.title')}<GuideLink /></h2>
    <p class="lede">{@html t('compare.lede')}</p>
    <Rendering />
    <Toggles />
    <CaptureProfile />
  </aside>
</div>
