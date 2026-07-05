import { test, expect, vi } from 'vitest'
import { render } from 'vitest-browser-react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { WikiPage } from './index'
import { api } from '@/lib/api'

vi.mock('@/routes/_authenticated/wiki', () => ({
  Route: { useSearch: () => ({ path: undefined }) },
}))

test('renders tree entries from the API', async () => {
  vi.spyOn(api, 'get').mockImplementation(((url: string) => {
    if (url === '/wiki/tree') return Promise.resolve({ data: ['index.md', 'pitfalls/a.md'] })
    return Promise.resolve({ data: '# page' })
  }) as never)
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const screen = await render(
    <QueryClientProvider client={qc}><WikiPage /></QueryClientProvider>
  )
  await expect.element(screen.getByText('pitfalls/a.md')).toBeVisible()
})
