import React from 'react'
import { Link } from '@tanstack/react-router'
import { useTranslation } from 'react-i18next'
import { BookText, Search, Settings, Activity } from 'lucide-react'

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const items: Array<{ to: any; icon: React.ElementType; key: string }> = [
  { to: '/wiki', icon: BookText, key: 'nav.wiki' },
  { to: '/search', icon: Search, key: 'nav.search' },
  { to: '/settings', icon: Settings, key: 'nav.settings' },
  { to: '/status', icon: Activity, key: 'nav.status' },
]

export function NavSidebar() {
  const { t } = useTranslation()
  return (
    <nav className='flex w-56 flex-col gap-1 border-r p-3'>
      <div className='mb-4 px-2 text-lg font-bold'>{t('app.title')}</div>
      {items.map(({ to, icon: Icon, key }) => (
        <Link key={to} to={to}
          className='flex items-center gap-2 rounded-md px-3 py-2 text-sm hover:bg-muted'
          activeProps={{ className: 'bg-muted font-medium' }}>
          <Icon className='size-4' />{t(key)}
        </Link>
      ))}
    </nav>
  )
}
