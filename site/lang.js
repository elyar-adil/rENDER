/* Choose only the default landing page automatically. Explicit language URLs
   always work, even when JavaScript or localStorage is unavailable. */
(function () {
  'use strict';
  const current = document.documentElement.lang.toLowerCase().startsWith('zh') ? 'zh' : 'en';
  const url = new URL(window.location.href);
  const explicit = url.searchParams.get('lang');
  const isChoice = explicit === 'zh' || explicit === 'en';
  let preferred = null;
  try {
    if (isChoice) localStorage.setItem('render-site-language', explicit);
    preferred = localStorage.getItem('render-site-language');
  } catch (_) {
    // Storage can be blocked or unavailable. The explicit URL still works.
  }
  const locale = (navigator.languages && navigator.languages[0]) || navigator.language || '';
  const automatic = String(locale).toLowerCase().startsWith('zh') ? 'zh' : 'en';
  const selected = isChoice ? explicit : (preferred === 'zh' || preferred === 'en' ? preferred : automatic);
  if (current === selected || (!isChoice && current === 'zh')) return;
  const target = new URL(current === 'zh' ? '../' : 'zh/', url);
  if (isChoice) target.searchParams.set('lang', selected);
  target.hash = url.hash;
  window.location.replace(target.href);
}());
