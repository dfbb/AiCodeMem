import { createFileRoute } from '@tanstack/react-router'
import { WikiPage } from '@/features/wiki'

export const Route = createFileRoute('/_authenticated/wiki')({
  validateSearch: (s: Record<string, unknown>) => ({
    path: typeof s.path === 'string' ? s.path : undefined,
  }),
  component: WikiPage,
})
