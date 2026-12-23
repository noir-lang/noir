import React, { useEffect, useRef, useState, type ReactNode } from 'react';
import { useLocation } from '@docusaurus/router';
import SearchPanel from './SearchPanel';
import styles from './styles.module.css';

function isTyping(event: KeyboardEvent): boolean {
  // `event.target` hides inputs inside a shadow root, such as the one of "Ask Cookbook".
  const element = event.composedPath()[0];
  return (
    element instanceof HTMLElement && (element.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(element.tagName))
  );
}

export default function Search(): ReactNode {
  const { pathname } = useLocation();
  const dialog = useRef<HTMLDialogElement>(null);
  const [isOpen, setIsOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [modifier, setModifier] = useState('Ctrl');
  const close = () => dialog.current?.close();

  useEffect(() => {
    if (/Mac|iPhone|iPad/.test(navigator.platform)) setModifier('⌘');
    const onKeyDown = (event: KeyboardEvent) => {
      const { key, ctrlKey, metaKey, altKey, shiftKey } = event;
      const shortcut = (ctrlKey || metaKey) && !altKey && !shiftKey && key.toLowerCase() === 'k';
      // Some keyboards type "/" with Shift, so Shift is allowed here.
      const slash = key === '/' && !ctrlKey && !metaKey && !altKey && !isTyping(event);
      if (shortcut || slash) {
        event.preventDefault();
        setIsOpen(true);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  useEffect(() => {
    if (isOpen) dialog.current?.showModal();
  }, [isOpen]);

  // The browser's Back button changes the page under an open dialog.
  useEffect(close, [pathname]);

  return (
    <>
      <button
        type="button"
        className={styles.trigger}
        aria-label="Search"
        aria-haspopup="dialog"
        onClick={() => setIsOpen(true)}
      >
        <svg width="16" height="16" viewBox="0 0 20 20" aria-hidden="true">
          <path
            d="M14 14l5 5M8.5 15.5a7 7 0 1 1 0-14 7 7 0 0 1 0 14z"
            stroke="currentColor"
            strokeWidth="2"
            fill="none"
          />
        </svg>
        <span className={styles.triggerLabel}>Search</span>
        <kbd>{modifier}</kbd>
        <kbd>K</kbd>
      </button>
      <dialog
        ref={dialog}
        className={styles.dialog}
        aria-label="Search the docs"
        onClose={() => {
          setIsOpen(false);
          setQuery('');
        }}
        onMouseDown={(event) => event.target === event.currentTarget && close()}
      >
        {isOpen && <SearchPanel query={query} onQueryChange={setQuery} onClose={close} />}
      </dialog>
    </>
  );
}
