import { useTranslation } from 'react-i18next'
import {
  Select, SelectContent, SelectItem, SelectTrigger, SelectValue,
} from '@/components/ui/select'

export function LanguageSelect() {
  const { t, i18n } = useTranslation()
  const current = localStorage.getItem('aicodemem_lang') ?? 'auto'
  function change(v: string) {
    if (v === 'auto') {
      localStorage.removeItem('aicodemem_lang')
      const nav = navigator.language.startsWith('zh') ? 'zh' : 'en'
      i18n.changeLanguage(nav)
    } else {
      localStorage.setItem('aicodemem_lang', v)
      i18n.changeLanguage(v)
    }
  }
  return (
    <Select defaultValue={current} onValueChange={change}>
      <SelectTrigger className='w-40'><SelectValue /></SelectTrigger>
      <SelectContent>
        <SelectItem value='auto'>{t('settings.langAuto')}</SelectItem>
        <SelectItem value='en'>{t('settings.langEn')}</SelectItem>
        <SelectItem value='zh'>{t('settings.langZh')}</SelectItem>
      </SelectContent>
    </Select>
  )
}
