import { test, expect, vi } from 'vitest'
import { render } from 'vitest-browser-react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { SettingsPage } from './index'
import { api } from '@/lib/api'

function wrap(ui: React.ReactNode) {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return <QueryClientProvider client={qc}>{ui}</QueryClientProvider>
}

test('prefills provider/model from GET and masks key as placeholder', async () => {
  vi.spyOn(api, 'get').mockResolvedValue({
    data: { llm: { provider: 'openai', base_url: 'https://api.openai.com/v1', model: 'gpt-x', api_key_masked: '****1234' } },
  } as never)
  const screen = await render(wrap(<SettingsPage />))
  // wait for the model value to be filled in
  const modelInput = screen.container.querySelector('input[name="model"]') as HTMLInputElement
  await vi.waitFor(() => expect(modelInput.value).toBe('gpt-x'))
  const keyInput = screen.container.querySelector('input[name="api_key"]') as HTMLInputElement
  expect(keyInput.placeholder).toContain('1234')
})

test('submits PUT with entered fields; empty key omitted', async () => {
  vi.spyOn(api, 'get').mockResolvedValue({
    data: { llm: { provider: 'openai', base_url: 'u', model: 'm', api_key_masked: '****9999' } },
  } as never)
  const put = vi.spyOn(api, 'put').mockResolvedValue({ status: 204 } as never)
  const screen = await render(wrap(<SettingsPage />))
  const modelInput = screen.container.querySelector('input[name="model"]') as HTMLInputElement
  await vi.waitFor(() => expect(modelInput.value).toBe('m'))
  await screen.getByRole('button', { name: /save|保存/i }).click()
  await vi.waitFor(() => expect(put).toHaveBeenCalled())
  const body = put.mock.calls[0][1] as { llm: { api_key?: string } }
  expect(body.llm.api_key ?? '').toBe('') // empty key => backend keeps current
})
