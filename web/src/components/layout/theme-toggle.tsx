import { Moon, Sun } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { toggleTheme } from '@/lib/theme'

export function ThemeToggle() {
  return (
    <Button variant='ghost' size='icon' onClick={toggleTheme} aria-label='toggle theme'>
      <Sun className='dark:hidden' /><Moon className='hidden dark:block' />
    </Button>
  )
}
