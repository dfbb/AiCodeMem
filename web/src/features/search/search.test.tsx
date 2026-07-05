import { test, expect, vi } from 'vitest'
import { render } from 'vitest-browser-react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { SearchPage } from './index'
import { api } from '@/lib/api'

vi.mock('@tanstack/react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-router')>()
  return { ...actual, useNavigate: () => vi.fn() }
})

test('typing a query shows results from the API', async () => {
  vi.spyOn(api, 'get').mockResolvedValue({
    data: [{ path: 'pitfalls/x.md', snippet: 'axum pooling', score: 1.2 }],
  } as never)
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const screen = await render(
    <QueryClientProvider client={qc}><SearchPage /></QueryClientProvider>
  )
  await screen.getByRole('searchbox').fill('axum')
  await expect.element(screen.getByText('pitfalls/x.md')).toBeVisible()
})
