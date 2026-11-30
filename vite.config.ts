import { defineConfig } from 'vite'
import react, { reactCompilerPreset } from '@vitejs/plugin-react'
import babel from '@rolldown/plugin-babel'
import { execFileSync } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import type { Plugin } from 'vite'

function getGitTag() {
  if (process.env.APP_VERSION && process.env.APP_VERSION.trim() !== '') {
    return process.env.APP_VERSION.trim()
  }
  if (process.env.VITE_APP_VERSION && process.env.VITE_APP_VERSION.trim() !== '') {
    return process.env.VITE_APP_VERSION.trim()
  }
  try {
    return execFileSync('git', ['describe', '--tags', '--exact-match', 'HEAD'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim()
  } catch {
    try {
      return execFileSync('git', ['describe', '--tags', '--abbrev=0'], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
      }).trim()
    } catch {
      return 'dev'
    }
  }
}

/** Stamps public/sw.js with a per-build id so each deployment installs a new service worker and cache. */
function serviceWorkerBuildId(): Plugin {
  let outDir = 'dist'
  return {
    name: 'service-worker-build-id',
    apply: 'build',
    configResolved(config) { outDir = resolve(config.root, config.build.outDir) },
    closeBundle() {
      const file = resolve(outDir, 'sw.js')
      const buildId = `${getGitTag()}-${randomUUID()}`
      writeFileSync(file, readFileSync(file, 'utf8').replaceAll('__BUILD_ID__', buildId))
    },
  }
}

// https://vite.dev/config/
export default defineConfig({
  server: {
    proxy: {
      '/api': {
        target: process.env.INVENTORY_API_TARGET ?? 'http://127.0.0.1:8080',
        changeOrigin: true,
        configure(proxy) {
          // The browser calls Vite on the same origin; the upstream request is server-to-server.
          proxy.on('proxyReq', (request) => request.removeHeader('origin'))
        },
      },
    },
  },
  define: {
    __APP_VERSION__: JSON.stringify(getGitTag()),
  },
  plugins: [
    react(),
    babel({ presets: [reactCompilerPreset()] }),
    serviceWorkerBuildId(),
  ],
  // No manualChunks: Rolldown pulls a manual chunk's dependencies (clsx, reselect, ...) into it, so every importer
  // of such a helper loaded the data grid, jsPDF and Leaflet vendors at startup. Automatic splitting keeps them lazy.
})
