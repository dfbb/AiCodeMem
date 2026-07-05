import { test, expect, vi, beforeEach } from 'vitest'
import { render } from 'vitest-browser-react'
import { I18nextProvider } from 'react-i18next'
import i18n from '@/lib/i18n'
import { LoginForm } from './login-form'
import { api } from '@/lib/api'
import { useAuthStore } from '@/stores/auth-store'

vi.mock('@tanstack/react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-router')>()
  return { ...actual, useNavigate: () => vi.fn() }
})

beforeEach(() => { localStorage.clear(); useAuthStore.getState().clear() })

function Wrapper({ children }: { children: React.ReactNode }) {
  return <I18nextProvider i18n={i18n}>{children}</I18nextProvider>
}

test('successful login stores the returned token', async () => {
  vi.spyOn(api, 'post').mockResolvedValueOnce({ data: { token: 'tok-42' } } as never)
  const screen = await render(<LoginForm />, { wrapper: Wrapper })
  await screen.getByLabelText(/web key|登录 key/i).fill('my-key')
  await screen.getByRole('button', { name: /sign in|登录/i }).click()
  await vi.waitFor(() => expect(useAuthStore.getState().token).toBe('tok-42'))
})

test('failed login shows error and stores no token', async () => {
  vi.spyOn(api, 'post').mockRejectedValueOnce({ response: { status: 401 } } as never)
  const screen = await render(<LoginForm />, { wrapper: Wrapper })
  await screen.getByLabelText(/web key|登录 key/i).fill('bad')
  await screen.getByRole('button', { name: /sign in|登录/i }).click()
  await expect.element(screen.getByText(/invalid key|无效的 key/i)).toBeVisible()
  expect(useAuthStore.getState().token).toBe('')
})
