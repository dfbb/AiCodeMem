import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { useNavigate } from '@tanstack/react-router'
import { api } from '@/lib/api'
import { useAuthStore } from '@/stores/auth-store'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'

export function LoginForm() {
  const { t } = useTranslation()
  const setToken = useAuthStore((s) => s.setToken)
  const navigate = useNavigate()
  const [key, setKey] = useState('')
  const [error, setError] = useState(false)

  async function onSubmit(e: React.FormEvent) {
    e.preventDefault()
    setError(false)
    try {
      const { data } = await api.post('/login', { key })
      setToken(data.token)
      navigate({ to: '/' })
    } catch {
      setError(true)
    }
  }

  return (
    <form onSubmit={onSubmit} className='mx-auto mt-32 flex w-80 flex-col gap-4'>
      <h1 className='text-xl font-semibold'>{t('login.title')}</h1>
      <div className='flex flex-col gap-2'>
        <Label htmlFor='key'>{t('login.keyLabel')}</Label>
        <Input id='key' type='password' value={key} onChange={(e) => setKey(e.target.value)} />
      </div>
      {error && <p className='text-sm text-destructive'>{t('login.error')}</p>}
      <Button type='submit'>{t('login.submit')}</Button>
    </form>
  )
}
