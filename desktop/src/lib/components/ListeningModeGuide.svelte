<script lang="ts">
  import {
    modeGuide,
    modeStatus,
    type ListeningLanguage,
  } from "../listeningModes";

  let {
    language = "es",
    wakeWord = null,
    mode = null,
  }: {
    language?: ListeningLanguage | string;
    wakeWord?: string | null;
    mode?: string | null;
  } = $props();

  const guide = $derived(modeGuide(language, wakeWord));
  const currentMode = $derived(
    mode ? modeStatus(mode, language, wakeWord) : null,
  );
</script>

<section class="mode-guide" aria-label={guide.title}>
  <h3>{guide.title}</h3>
  <p class="intro">{guide.intro}</p>
  {#if currentMode}
    <p class="current" data-mode={mode}>{currentMode}</p>
  {/if}
  <ul>
    {#each guide.bullets as bullet (bullet.term)}
      <li>
        <strong>{bullet.term}:</strong>
        {bullet.text}
      </li>
    {/each}
  </ul>
</section>

<style>
  .mode-guide {
    margin: 0 0 18px;
    padding: 14px 16px;
    border: 1px solid #2f3d4d;
    border-radius: 10px;
    background: #121820;
    color: #d8e2ee;
  }

  h3 {
    margin: 0 0 6px;
    font-size: 16px;
  }

  .intro {
    margin: 0 0 10px;
    color: #9aa7b5;
    font-size: 14px;
  }

  .current {
    margin: 0 0 10px;
    font-size: 14px;
    font-weight: 650;
  }

  ul {
    margin: 0;
    padding-left: 18px;
    font-size: 14px;
    line-height: 1.45;
  }

  li + li {
    margin-top: 6px;
  }

  strong {
    color: #e7ecf2;
  }
</style>
