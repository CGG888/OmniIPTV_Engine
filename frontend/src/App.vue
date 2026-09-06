<script setup lang="ts">
import { ref, onMounted, onUnmounted } from 'vue'

// Types
interface Channel {
  id: number
  name: string
  status: string
  active_source: number
}

interface Stats {
  uptime_seconds: number
  channel_count: number
  version: string
}

// State
const channels = ref<Channel[]>([])
const stats = ref<Stats | null>(null)
const wsConnected = ref(false)
const selectedChannel = ref<Channel | null>(null)
const ws = ref<WebSocket | null>(null)

// WebSocket connection
function connectWs() {
  const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  const wsUrl = `${protocol}//${window.location.host}/api/ws`

  ws.value = new WebSocket(wsUrl)

  ws.value.onopen = () => {
    wsConnected.value = true
    console.log('WebSocket connected')
  }

  ws.value.onmessage = (event) => {
    try {
      const msg = JSON.parse(event.data)
      if (msg.type === 'Stats') {
        stats.value = {
          uptime_seconds: msg.uptime_secs,
          channel_count: msg.channel_count,
          version: '1.0.0'
        }
      }
    } catch (e) {
      console.error('Failed to parse WS message', e)
    }
  }

  ws.value.onclose = () => {
    wsConnected.value = false
    // Reconnect after 5 seconds
    setTimeout(connectWs, 5000)
  }
}

// Fetch channels
async function fetchChannels() {
  try {
    const res = await fetch('/api/channels')
    const data = await res.json()
    if (data.success) {
      channels.value = data.data
    }
  } catch (e) {
    console.error('Failed to fetch channels', e)
  }
}

// Fetch stats
async function fetchStats() {
  try {
    const res = await fetch('/api/status')
    const data = await res.json()
    if (data.success) {
      stats.value = data.data
    }
  } catch (e) {
    console.error('Failed to fetch stats', e)
  }
}

// Switch channel source
async function switchSource(channelId: number) {
  try {
    const res = await fetch(`/api/channels/${channelId}/switch`, { method: 'POST' })
    const data = await res.json()
    if (data.success) {
      await fetchChannels()
    }
  } catch (e) {
    console.error('Failed to switch source', e)
  }
}

// Format uptime
function formatUptime(seconds: number): string {
  const days = Math.floor(seconds / 86400)
  const hours = Math.floor((seconds % 86400) / 3600)
  const mins = Math.floor((seconds % 3600) / 60)
  if (days > 0) return `${days}天 ${hours}小时`
  if (hours > 0) return `${hours}小时 ${mins}分钟`
  return `${mins}分钟`
}

onMounted(() => {
  fetchChannels()
  fetchStats()
  connectWs()

  // Poll stats every 30 seconds
  const interval = setInterval(fetchStats, 30000)
  onUnmounted(() => clearInterval(interval))
})
</script>

<template>
  <div class="min-h-screen bg-gray-950 text-gray-100">
    <!-- Header -->
    <header class="border-b border-gray-800 bg-gray-900">
      <div class="mx-auto max-w-7xl px-4 py-4">
        <div class="flex items-center justify-between">
          <div class="flex items-center gap-4">
            <img
              src="/logo-icon.svg"
              alt="OmniIPTV Engine logo"
              class="h-9 w-9 shrink-0"
            />
            <div class="flex items-center gap-4">
              <h1 class="text-2xl font-bold text-white">OmniIPTV Engine</h1>
              <span v-if="wsConnected" class="badge badge-success">已连接</span>
              <span v-else class="badge badge-error">断开</span>
            </div>
          </div>
          <div v-if="stats" class="text-sm text-gray-400">
            运行时间: {{ formatUptime(stats.uptime_seconds) }} | 频道: {{ stats.channel_count }}
          </div>
        </div>
      </div>
    </header>

    <!-- Main Content -->
    <main class="mx-auto max-w-7xl px-4 py-8">
      <!-- Stats Cards -->
      <div class="mb-8 grid grid-cols-1 gap-4 sm:grid-cols-3">
        <div class="rounded-lg border border-gray-800 bg-gray-900 p-6">
          <div class="text-sm text-gray-400">运行时间</div>
          <div class="mt-2 text-2xl font-bold">
            {{ stats ? formatUptime(stats.uptime_seconds) : '-' }}
          </div>
        </div>
        <div class="rounded-lg border border-gray-800 bg-gray-900 p-6">
          <div class="text-sm text-gray-400">频道数量</div>
          <div class="mt-2 text-2xl font-bold">{{ stats?.channel_count ?? '-' }}</div>
        </div>
        <div class="rounded-lg border border-gray-800 bg-gray-900 p-6">
          <div class="text-sm text-gray-400">版本</div>
          <div class="mt-2 text-2xl font-bold">{{ stats?.version ?? '-' }}</div>
        </div>
      </div>

      <!-- Channel List -->
      <div class="rounded-lg border border-gray-800 bg-gray-900">
        <div class="border-b border-gray-800 px-6 py-4">
          <h2 class="text-lg font-semibold">频道管理</h2>
        </div>
        <div class="divide-y divide-gray-800">
          <div
            v-for="channel in channels"
            :key="channel.id"
            class="flex items-center justify-between px-6 py-4"
          >
            <div>
              <div class="font-medium">{{ channel.name }}</div>
              <div class="text-sm text-gray-400">
                源 {{ channel.active_source + 1 }} | {{ channel.status }}
              </div>
            </div>
            <button
              @click="switchSource(channel.id)"
              class="rounded bg-blue-600 px-4 py-2 text-sm font-medium hover:bg-blue-700"
            >
              切换源
            </button>
          </div>
          <div v-if="channels.length === 0" class="px-6 py-8 text-center text-gray-400">
            暂无频道数据
          </div>
        </div>
      </div>
    </main>
  </div>
</template>

<style scoped>
.badge {
  @apply rounded px-2 py-0.5 text-xs font-medium;
}
.badge-success {
  @apply bg-green-900 text-green-300;
}
.badge-error {
  @apply bg-red-900 text-red-300;
}
</style>
