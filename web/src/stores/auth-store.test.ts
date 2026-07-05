import { test, expect, beforeEach } from 'vitest'
import { useAuthStore } from './auth-store'

beforeEach(() => { localStorage.clear(); useAuthStore.getState().clear() })

test('setToken persists to localStorage and clear wipes it', () => {
  useAuthStore.getState().setToken('abc123')
  expect(useAuthStore.getState().token).toBe('abc123')
  expect(localStorage.getItem('aicodemem_token')).toBe('abc123')
  useAuthStore.getState().clear()
  expect(useAuthStore.getState().token).toBe('')
  expect(localStorage.getItem('aicodemem_token')).toBeNull()
})
