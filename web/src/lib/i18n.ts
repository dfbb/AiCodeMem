import i18n from 'i18next'
import { initReactI18next } from 'react-i18next'
import LanguageDetector from 'i18next-browser-languagedetector'
import en from '@/locales/en.json'
import zh from '@/locales/zh.json'

i18n
  .use(LanguageDetector)
  .use(initReactI18next)
  .init({
    resources: { en: { translation: en }, zh: { translation: zh } },
    fallbackLng: 'en',
    supportedLngs: ['en', 'zh'],
    // zh-CN / zh-TW etc. → zh
    load: 'languageOnly',
    detection: {
      // manual choice in localStorage wins; then navigator; fallback en.
      order: ['localStorage', 'navigator'],
      lookupLocalStorage: 'aicodemem_lang',
      caches: ['localStorage'],
    },
    interpolation: { escapeValue: false },
  })

export default i18n
