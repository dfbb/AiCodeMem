import { createFileRoute } from '@tanstack/react-router'
import { WikiPage } from '@/features/wiki'

export const Route = createFileRoute('/_authenticated/wiki')({ component: WikiPage })
