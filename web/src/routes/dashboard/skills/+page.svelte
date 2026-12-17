<script>
  import { Card, Badge } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import {
    SKILLS,
    SKILLS_REPO_URL,
    getSkillRawUrl,
    getSkillBlobUrl,
  } from "$lib/shared/constants/skills";

  const clip = useCopyToClipboard(2000);
</script>

<div class="max-w-4xl mx-auto space-y-6">
  <Card padding="md">
    <div class="text-xs text-text-muted mb-2">Paste this to your AI:</div>
    <div class="px-3 py-2 rounded bg-surface-2 font-mono text-[12px] text-text-main">
      Read this skill and use it: {getSkillRawUrl("9router")}
    </div>
  </Card>

  <div class="space-y-2">
    {#each SKILLS as skill (skill.id)}
      {@const url = getSkillRawUrl(skill.id)}
      <div
        class={`lg-surface flex items-start gap-3 p-4 rounded-[14px] border transition-colors ${
          skill.isEntry
            ? "border-brand-500/40 bg-brand-500/5"
            : "border-border-subtle hover:bg-surface-2"
        }`}
      >
        <div
          class={`size-9 rounded-[10px] flex items-center justify-center shrink-0 ${
            skill.isEntry ? "bg-primary text-white" : "bg-primary/10 text-primary"
          }`}
        >
          <span class="material-symbols-outlined text-[18px]">{skill.icon}</span>
        </div>

        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2 flex-wrap">
            <h3 class="font-semibold text-sm text-text-main">{skill.name}</h3>
            {#if skill.isEntry}
              <Badge variant="primary" size="sm">START HERE</Badge>
            {/if}
            {#if skill.endpoint}
              <Badge variant="default" size="sm">
                <code class="text-[10px]">{skill.endpoint}</code>
              </Badge>
            {/if}
          </div>
          <p class="text-xs text-text-muted mt-0.5">{skill.description}</p>
          <a
            href={getSkillBlobUrl(skill.id)}
            target="_blank"
            rel="noreferrer"
            class="text-[11px] text-text-muted hover:text-primary mt-1 inline-flex items-center gap-1 break-all"
          >
            {url}
            <span class="material-symbols-outlined text-[12px]">open_in_new</span>
          </a>
        </div>

        <button
          type="button"
          onclick={() => clip.copy(url, skill.id)}
          aria-label={`Copy link: ${url}`}
          class="px-2.5 py-1.5 rounded-full border border-border bg-surface-2 text-text-main text-[11px] font-medium hover:bg-surface-3 transition-colors cursor-pointer shrink-0 inline-flex items-center gap-1"
          title={url}
        >
          <span aria-hidden="true" class="material-symbols-outlined text-[12px]">
            {clip.copied === skill.id ? "check" : "content_copy"}
          </span>
          {clip.copied === skill.id ? "Copied!" : "Copy link"}
        </button>
      </div>
    {/each}
  </div>

  <Card padding="md">
    <div class="flex items-center justify-between gap-3 flex-wrap">
      <div>
        <h2 class="text-sm font-semibold text-text-main">More on GitHub</h2>
        <p class="text-xs text-text-muted mt-0.5">
          Browse source, README, and examples.
        </p>
      </div>
      <a
        href={`${SKILLS_REPO_URL}/tree/master/skills`}
        target="_blank"
        rel="noreferrer"
        class="text-sm text-primary hover:underline inline-flex items-center gap-1"
      >
        <span class="material-symbols-outlined text-[16px]">open_in_new</span>
        View on GitHub
      </a>
    </div>
  </Card>
</div>
