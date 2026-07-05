import { useTranslation } from 'react-i18next'
import { toast } from 'sonner'
import { useStatus, useTriggerScan } from './use-status'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'

export function StatusPage() {
  const { t } = useTranslation()
  const { data } = useStatus()
  const scan = useTriggerScan()

  const cards = [
    { label: t('status.wikiPages'), value: data?.wiki_pages ?? 0 },
    { label: t('status.improved'), value: data?.markers_summary.improved ?? 0 },
    { label: t('status.unchanged'), value: data?.markers_summary.unchanged ?? 0 },
    { label: t('status.regressed'), value: data?.markers_summary.regressed ?? 0 },
  ]

  return (
    <div className='mx-auto max-w-3xl'>
      <div className='mb-6 flex items-center justify-between'>
        <h1 className='text-2xl font-bold'>{t('status.title')}</h1>
        <Button onClick={() => scan.mutate(undefined, {
          onSuccess: () => toast.success(t('status.scanTriggered')) })}>
          {t('status.scanNow')}
        </Button>
      </div>
      <div className='grid grid-cols-2 gap-4 md:grid-cols-4'>
        {cards.map((c) => (
          <Card key={c.label} className='p-4'>
            <div className='text-3xl font-bold'>{c.value}</div>
            <div className='text-sm text-muted-foreground'>{c.label}</div>
          </Card>
        ))}
      </div>
      {data && (
        <p className='mt-6 text-sm text-muted-foreground'>
          {t('status.version')}: {data.version}
        </p>
      )}
    </div>
  )
}
