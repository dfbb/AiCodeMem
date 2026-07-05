import { Outlet } from '@tanstack/react-router'
import { NavSidebar } from './nav-sidebar'
import { ThemeToggle } from './theme-toggle'

export function AppShell() {
  return (
    <div className='flex h-svh'>
      <NavSidebar />
      <div className='flex flex-1 flex-col overflow-hidden'>
        <header className='flex h-14 items-center justify-end border-b px-4'>
          <ThemeToggle />
        </header>
        <main className='flex-1 overflow-auto p-6'><Outlet /></main>
      </div>
    </div>
  )
}
