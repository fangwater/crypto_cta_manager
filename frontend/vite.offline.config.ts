import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

// The offline NAV page is a separate system: its own entry, output and API.
export default defineConfig({
  root: 'offline',
  plugins: [react(), tailwindcss()],
  build: { outDir: '../dist-offline', emptyOutDir: true, chunkSizeWarningLimit: 900 },
  server: { host: '127.0.0.1', port: 5175, proxy: { '/api': 'http://127.0.0.1:18301' } },
})
