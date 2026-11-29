import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import App from './App';
import { I18nProvider } from './i18n';
import './index.css';

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    {/* 069/S2（T243）：双语底座挂根部——语言真源 codinghub:lang 全站生效 */}
    <I18nProvider>
      <App />
    </I18nProvider>
  </StrictMode>,
);
