// A touch screen never shows a title attribute: a tap on something that has one shows
// it in a bubble. One listener for the whole page; a mouse keeps the browser's own tooltip.
import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import linkStyles from 'Components/Link/Link.module.css';
import styles from './TouchTooltip.module.css';

// what a tap already does something on; Link also renders table rows and headers
const PRESSABLE = `a, button, input, select, textarea, label, .${linkStyles.link}`;
const MARGIN = 8;

interface Tip {
  text: string;
  // where the finger was, and the edges of the element
  x: number;
  top: number;
  bottom: number;
}

function findTip(event: PointerEvent): Tip | null {
  const target = event.target as Element;
  const titled = target.closest<HTMLElement>('[title]');

  if (event.pointerType !== 'touch' || !titled?.title || target.closest(PRESSABLE)) {
    return null;
  }

  const { top, bottom } = titled.getBoundingClientRect();

  return { text: titled.title, x: event.clientX, top, bottom };
}

function TouchTooltip() {
  const [tip, setTip] = useState<Tip | null>(null);
  const bubbleRef = useRef<HTMLDivElement>(null);
  const isOpen = tip !== null;

  useEffect(() => {
    // not click: iOS sends none for an element without a handler. A scroll sends no pointerup
    const handlePointerUp = (event: PointerEvent) => {
      // a tap on the bubble must not reach what is under it
      if (!bubbleRef.current?.contains(event.target as Node)) {
        setTip(findTip(event));
      }
    };

    document.addEventListener('pointerup', handlePointerUp);

    return () => document.removeEventListener('pointerup', handlePointerUp);
  }, []);

  useEffect(() => {
    if (!isOpen) {
      return;
    }

    const close = () => setTip(null);
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        // the bubble only, not the window under it
        event.stopPropagation();
        close();
      }
    };

    window.addEventListener('scroll', close, true);
    window.addEventListener('resize', close);
    window.addEventListener('popstate', close);
    window.addEventListener('keydown', handleKeyDown, true);

    return () => {
      window.removeEventListener('scroll', close, true);
      window.removeEventListener('resize', close);
      window.removeEventListener('popstate', close);
      window.removeEventListener('keydown', handleKeyDown, true);
    };
  }, [isOpen]);

  // below the element, above it when there is no room, always inside the screen
  useLayoutEffect(() => {
    const bubble = bubbleRef.current;

    if (!tip || !bubble) {
      return;
    }

    const { clientWidth, clientHeight } = document.documentElement;
    const { width, height } = bubble.getBoundingClientRect();
    const below = tip.bottom + MARGIN;
    const top = below + height + MARGIN <= clientHeight ? below : tip.top - MARGIN - height;
    const clamp = (value: number, max: number) => Math.max(MARGIN, Math.min(value, max - MARGIN));

    bubble.style.left = `${clamp(tip.x - width / 2, clientWidth - width)}px`;
    bubble.style.top = `${clamp(top, clientHeight - height)}px`;
  }, [tip]);

  // the status is there before its text, so that a screen reader reads the text when it comes
  return createPortal(
    <div role="status">
      {tip ? (
        <div ref={bubbleRef} className={styles.bubble}>
          {tip.text}
        </div>
      ) : null}
    </div>,
    document.body
  );
}

export default TouchTooltip;
