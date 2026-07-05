import { create } from 'zustand'

const KEY = 'aicodemem_token'

interface AuthState {
  token: string
  setToken: (t: string) => void
  clear: () => void
}

export const useAuthStore = create<AuthState>((set) => ({
  token: localStorage.getItem(KEY) ?? '',
  setToken: (t) => { localStorage.setItem(KEY, t); set({ token: t }) },
  clear: () => { localStorage.removeItem(KEY); set({ token: '' }) },
}))
