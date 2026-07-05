import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'

export function useWikiTree() {
  return useQuery({
    queryKey: ['wiki', 'tree'],
    queryFn: async () => (await api.get<string[]>('/wiki/tree')).data,
  })
}

export function useWikiPage(path: string | null) {
  return useQuery({
    queryKey: ['wiki', 'page', path],
    enabled: !!path,
    queryFn: async () => (await api.get<string>('/wiki/page', { params: { path } })).data,
  })
}
