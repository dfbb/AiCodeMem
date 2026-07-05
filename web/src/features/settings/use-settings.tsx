import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { api } from '@/lib/api'

export interface SettingsView {
  llm: { provider: string; base_url: string; model: string; api_key_masked: string }
}
export interface LlmUpdate {
  provider?: string; base_url?: string; model?: string; api_key?: string
}

export function useSettings() {
  return useQuery({
    queryKey: ['settings'],
    queryFn: async () => (await api.get<SettingsView>('/settings')).data,
  })
}

export function useSaveSettings() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: async (up: LlmUpdate) => { await api.put('/settings', { llm: up }) },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['settings'] }),
  })
}
