<script>
  import { page } from "$app/state";
  import { goto } from "$app/navigation";
  import { RequestLogger, SegmentedControl, UsageStats } from "$lib/shared/components";
  import RequestDetailsTab from "./components/RequestDetailsTab.svelte";

  const PERIODS = [
    { value: "today", label: "Today" },
    { value: "24h", label: "24h" },
    { value: "7d", label: "7D" },
    { value: "30d", label: "30D" },
    { value: "60d", label: "60D" },
    { value: "all", label: "All" },
  ];

  let period = $state("today");

  let tabFromUrl = $derived(page.url.searchParams.get("tab"));
  let activeTab = $derived(
    tabFromUrl && ["overview", "logs", "details"].includes(tabFromUrl) ? tabFromUrl : "overview"
  );

  function handleTabChange(value) {
    if (value === activeTab) return;
    const params = new URLSearchParams(page.url.searchParams);
    params.set("tab", value);
    goto(`/dashboard/usage?${params.toString()}`, { noScroll: true });
  }
</script>

<div class="flex min-w-0 flex-col gap-6 px-1 sm:px-0">
  <!-- Tabs + period selector on same row -->
  <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
    <SegmentedControl
      options={[
        { value: "overview", label: "Overview" },
        { value: "details", label: "Details" },
      ]}
      value={activeTab}
      onChange={handleTabChange}
      className="w-full sm:w-auto"
    />
    {#if activeTab === "overview"}
      <SegmentedControl
        options={PERIODS}
        value={period}
        onChange={(v) => (period = v)}
        size="sm"
        className="w-full sm:w-auto"
      />
    {/if}
  </div>

  {#if activeTab === "overview"}
    <UsageStats {period} setPeriod={(v) => (period = v)} hidePeriodSelector />
  {/if}
  {#if activeTab === "logs"}
    <RequestLogger />
  {/if}
  {#if activeTab === "details"}
    <RequestDetailsTab />
  {/if}
</div>
