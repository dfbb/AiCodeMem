import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { api } from '@/lib/api'

export interface Status {
  initialized: boolean
  wiki_pages: number
  markers_summary: { improved: number; unchanged: number; regressed: number }
  version: string
}

export function useStatus() {
  return useQuery({
    queryKey: ['status'],
    queryFn: async () => (await api.get<Status>('/status')).data,
  })
}

export function useTriggerScan() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: async () => { await api.post('/scan') },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['status'] }),
  })
}
