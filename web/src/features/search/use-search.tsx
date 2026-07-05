import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'

export interface Hit { path: string; snippet: string; score: number }

export function useSearch(q: string) {
  return useQuery({
    queryKey: ['search', q],
    enabled: q.trim().length > 0,
    queryFn: async () =>
      (await api.get<Hit[]>('/wiki/search', { params: { q, limit: 20 } })).data,
  })
}
