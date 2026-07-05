import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { useNavigate } from '@tanstack/react-router'
import { useSearch } from './use-search'
import { Input } from '@/components/ui/input'

export function SearchPage() {
  const { t } = useTranslation()
  const navigate = useNavigate()
  const [raw, setRaw] = useState('')
  const [q, setQ] = useState('')
  useEffect(() => {
    const id = setTimeout(() => setQ(raw), 250)
    return () => clearTimeout(id)
  }, [raw])
  const { data } = useSearch(q)

  return (
    <div className='mx-auto max-w-2xl'>
      <Input type='search' role='searchbox' placeholder={t('search.placeholder')}
        value={raw} onChange={(e) => setRaw(e.target.value)} />
      <ul className='mt-4 flex flex-col gap-2'>
        {q && data?.length === 0 && <li className='text-muted-foreground'>{t('search.noResults')}</li>}
        {data?.map((h) => (
          <li key={h.path}>
            <button className='w-full rounded-md border p-3 text-left hover:bg-muted'
              onClick={() => navigate({ to: '/wiki', search: { path: h.path } })}>
              <div className='font-medium'>{h.path}</div>
              <div className='text-sm text-muted-foreground'>{h.snippet}</div>
            </button>
          </li>
        ))}
      </ul>
    </div>
  )
}
