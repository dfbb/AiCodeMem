import { useEffect } from 'react'
import { useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import { useTranslation } from 'react-i18next'
import { toast } from 'sonner'
import { useSettings, useSaveSettings } from './use-settings'
import { LanguageSelect } from './language-select'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'

const schema = z.object({
  provider: z.string().min(1),
  base_url: z.string().min(1),
  model: z.string().min(1),
  api_key: z.string().optional(),
})
type FormValues = z.infer<typeof schema>

export function SettingsPage() {
  const { t } = useTranslation()
  const { data } = useSettings()
  const save = useSaveSettings()
  const form = useForm<FormValues>({ resolver: zodResolver(schema),
    defaultValues: { provider: '', base_url: '', model: '', api_key: '' } })

  useEffect(() => {
    if (data) form.reset({
      provider: data.llm.provider, base_url: data.llm.base_url,
      model: data.llm.model, api_key: '',
    })
  }, [data]) // eslint-disable-line react-hooks/exhaustive-deps

  function onSubmit(v: FormValues) {
    save.mutate(v, { onSuccess: () => toast.success(t('settings.saved')) })
  }

  return (
    <div className='mx-auto max-w-lg'>
      <h1 className='mb-6 text-2xl font-bold'>{t('settings.title')}</h1>
      <form onSubmit={form.handleSubmit(onSubmit)} className='flex flex-col gap-4'>
        <Field label={t('settings.provider')} {...form.register('provider')} />
        <Field label={t('settings.baseUrl')} {...form.register('base_url')} />
        <Field label={t('settings.model')} {...form.register('model')} />
        <div className='flex flex-col gap-2'>
          <Label htmlFor='api_key'>{t('settings.apiKey')}</Label>
          <Input id='api_key' type='password'
            placeholder={data?.llm.api_key_masked || t('settings.apiKeyHint')}
            {...form.register('api_key')} />
          <p className='text-xs text-muted-foreground'>{t('settings.apiKeyHint')}</p>
        </div>
        <Button type='submit'>{t('settings.save')}</Button>
      </form>
      <div className='mt-8 flex items-center justify-between border-t pt-6'>
        <Label>{t('settings.language')}</Label>
        <LanguageSelect />
      </div>
    </div>
  )
}

function Field({ label, ...props }: { label: string } & React.ComponentProps<typeof Input>) {
  return (
    <div className='flex flex-col gap-2'>
      <Label>{label}</Label>
      <Input {...props} />
    </div>
  )
}
