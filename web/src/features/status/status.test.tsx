import { test, expect, vi } from 'vitest'
import { render } from 'vitest-browser-react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { StatusPage } from './index'
import { api } from '@/lib/api'

function wrap(ui: React.ReactNode) {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return <QueryClientProvider client={qc}>{ui}</QueryClientProvider>
}

test('shows marker counts from status', async () => {
  vi.spyOn(api, 'get').mockResolvedValue({
    data: { initialized: true, wiki_pages: 12,
      markers_summary: { improved: 3, unchanged: 5, regressed: 1 }, version: '0.1.0' },
  } as never)
  const screen = await render(wrap(<StatusPage />))
  await expect.element(screen.getByText('12')).toBeVisible()
  await expect.element(screen.getByText('3')).toBeVisible()
})

test('scan button posts to /scan', async () => {
  vi.spyOn(api, 'get').mockResolvedValue({
    data: { initialized: true, wiki_pages: 0,
      markers_summary: { improved: 0, unchanged: 0, regressed: 0 }, version: '0.1.0' },
  } as never)
  const post = vi.spyOn(api, 'post').mockResolvedValue({ status: 202 } as never)
  const screen = await render(wrap(<StatusPage />))
  await screen.getByRole('button', { name: /scan now|立即扫描|scanNow/i }).click()
  await vi.waitFor(() => expect(post).toHaveBeenCalledWith('/scan'))
})
