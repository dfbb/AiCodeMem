import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { useWikiTree, useWikiPage } from './use-wiki'
import { SafeMarkdown } from '@/lib/markdown'
import { cn } from '@/lib/utils'
import { Route } from '@/routes/_authenticated/wiki'

export function WikiPage() {
  const { t } = useTranslation()
  const search = Route.useSearch()
  const tree = useWikiTree()
  const [selected, setSelected] = useState<string | null>(() => search.path ?? null)
  const page = useWikiPage(selected)

  return (
    <div className='flex h-full gap-4'>
      <aside className='w-64 shrink-0 overflow-auto border-r pr-3'>
        {tree.data?.map((p) => (
          <button key={p} onClick={() => setSelected(p)}
            className={cn('block w-full truncate rounded px-2 py-1 text-left text-sm hover:bg-muted',
              selected === p && 'bg-muted font-medium')}>
            {p}
          </button>
        ))}
      </aside>
      <section className='flex-1 overflow-auto'>
        {!selected && <p className='text-muted-foreground'>{t('wiki.empty')}</p>}
        {selected && page.isLoading && <p>{t('wiki.loading')}</p>}
        {selected && page.data && <SafeMarkdown source={page.data} />}
      </section>
    </div>
  )
}
