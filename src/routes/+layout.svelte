<script lang="ts">
  // Bundled into the app (woff2, variable weight, OFL-1.1), so the window looks the same on every
  // machine and never reaches for a font CDN.
  import "@fontsource-variable/open-sans";
  import "../theme.css";
  import type { Snippet } from "svelte";

  let { children }: { children: Snippet } = $props();
</script>

{@render children()}
