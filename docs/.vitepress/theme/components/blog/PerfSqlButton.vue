<script setup lang="ts">
import { computed, nextTick, ref } from 'vue'

// Small "SQL" button for the perf figures' readout line. The SQL text for all 121 queries
// lives in ./data/perfSql and is only fetched (dynamic import) the first time a dialog opens.
const props = defineProps<{ name: string; zh?: boolean }>()

const dlg = ref<HTMLDialogElement | null>(null)
const mounted = ref(false)
const sql = ref('')
const copied = ref(false)
let cache: Record<string, string> | null = null

const label = computed(() => {
  const n = props.name
  return n.startsWith('DS') ? `TPC-DS Q${n.slice(2)}` : `TPC-H ${n}`
})

const KW = new Set(
  (
    'select from where and or not in exists as group by order having limit join left right inner outer full cross on ' +
    'union all intersect except with case when then else end between like is null distinct sum avg count min max ' +
    'cast date interval rollup over partition rank asc desc nulls first last substring extract year coalesce ' +
    'grouping stddev_samp row_number dense_rank rows unbounded preceding following current range'
  ).split(' '),
)

const tokens = computed(() => {
  const out: { t: string; k: boolean }[] = []
  const re = /('[^']*'|--[^\n]*|[A-Za-z_][A-Za-z0-9_]*|[^A-Za-z_']+)/g
  for (const m of sql.value.matchAll(re)) {
    const t = m[0]
    const k = /^[A-Za-z_]/.test(t) && KW.has(t.toLowerCase())
    const last = out[out.length - 1]
    if (!k && last && !last.k) last.t += t
    else out.push({ t, k })
  }
  return out
})

async function open() {
  if (!cache) cache = (await import('./data/perfSql')).PERF_SQL
  sql.value = cache[props.name] ?? ''
  copied.value = false
  mounted.value = true
  await nextTick()
  if (dlg.value && !dlg.value.open) dlg.value.showModal()
}

function close() {
  dlg.value?.close()
}

function onClick(evt: MouseEvent) {
  // Clicks on the ::backdrop land on the <dialog> element itself.
  if (evt.target === dlg.value) close()
}

async function copy() {
  try {
    await navigator.clipboard.writeText(sql.value)
    copied.value = true
    setTimeout(() => (copied.value = false), 1500)
  } catch {
    /* clipboard unavailable: text stays selectable */
  }
}
</script>

<template>
  <button
    type="button"
    class="blog-sql-btn"
    aria-haspopup="dialog"
    :aria-label="zh ? `查看 ${label} 的 SQL` : `View SQL for ${label}`"
    @click.stop="open"
  >
    SQL
  </button>
  <Teleport v-if="mounted" to="body">
    <dialog
      ref="dlg"
      class="blog-sql-dlg"
      :aria-labelledby="`blog-sql-t-${name}`"
      @click="onClick"
      @close="copied = false"
    >
      <header>
        <span :id="`blog-sql-t-${name}`" class="t">{{ label }} · SQL</span>
        <button type="button" @click="copy">{{ copied ? (zh ? '已复制' : 'Copied') : zh ? '复制' : 'Copy' }}</button>
        <button type="button" :aria-label="zh ? '关闭' : 'Close'" @click="close">✕</button>
      </header>
      <pre tabindex="0"><code><template v-for="(tk, i) in tokens" :key="i"><span v-if="tk.k" class="k">{{ tk.t }}</span><template v-else>{{ tk.t }}</template></template></code></pre>
    </dialog>
  </Teleport>
</template>
