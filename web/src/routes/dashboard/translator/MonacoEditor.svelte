<script>
  import { untrack } from "svelte";

  let {
    height = "400px",
    defaultLanguage = "json",
    value = "",
    onChange,
    theme = "vs",
    options = {},
  } = $props();

  let containerEl = $state(null);
  let editor = null;
  let monacoMod = null;
  let suppressChange = false;

  $effect(() => {
    const el = containerEl;
    if (!el) return;
    let cancelled = false;

    Promise.all([
      import("monaco-editor"),
      import("monaco-editor/editor/editor.worker?worker"),
      import("monaco-editor/language/json/json.worker?worker"),
    ]).then(([monaco, { default: EditorWorker }, { default: JsonWorker }]) => {
      if (cancelled || !el) return;
      monacoMod = monaco;
      if (typeof window !== "undefined" && !window.MonacoEnvironment) {
        window.MonacoEnvironment = {
          getWorker(_workerId, label) {
            if (label === "json") {
              return new JsonWorker();
            }
            return new EditorWorker();
          },
        };
      }
      const initialValue = untrack(() => value || "");
      const initialTheme = untrack(() => theme);
      const initialLang = untrack(() => defaultLanguage);
      const initialOpts = untrack(() => options);

      editor = monaco.editor.create(el, {
        value: initialValue,
        language: initialLang,
        theme: initialTheme,
        ...initialOpts,
      });

      editor.onDidChangeModelContent(() => {
        if (suppressChange) return;
        onChange?.(editor.getValue());
      });
    });

    return () => {
      cancelled = true;
      if (editor) {
        editor.dispose();
        editor = null;
      }
    };
  });

  $effect(() => {
    const nextVal = value || "";
    if (editor && editor.getValue() !== nextVal) {
      suppressChange = true;
      editor.setValue(nextVal);
      suppressChange = false;
    }
  });

  $effect(() => {
    const nextTheme = theme;
    if (monacoMod && editor) {
      monacoMod.editor.setTheme(nextTheme);
    }
  });
</script>

<div bind:this={containerEl} style={`height: ${height}; width: 100%;`}></div>
