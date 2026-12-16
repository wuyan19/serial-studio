import { useCallback, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";

export function TabOverflow({ scrollRef, children }: {
  scrollRef: RefObject<HTMLDivElement>;
  children: ReactNode;
}) {
  const stripRef = useRef<HTMLDivElement>(null);
  const [edges, setEdges] = useState({ before: false, after: false });
  const measure = useCallback(() => {
    const strip = stripRef.current;
    const scroll = scrollRef.current;
    if (!strip || !scroll) return;
    // Compare against the full strip so controls cannot create their own overflow.
    const overflow = scroll.scrollWidth > strip.clientWidth + 1;
    const before = overflow && scroll.scrollLeft > 1;
    const after = overflow && scroll.scrollWidth - scroll.clientWidth - scroll.scrollLeft > 1;
    setEdges(previous => previous.before === before && previous.after === after
      ? previous : { before, after });
  }, [scrollRef]);

  useLayoutEffect(() => {
    const scroll = scrollRef.current;
    if (!scroll) return;
    // Keep the last tab flush when the visible controls change the viewport width.
    if (edges.before && !edges.after) {
      scroll.scrollLeft = scroll.scrollWidth - scroll.clientWidth;
    }
    measure();
  }, [edges, measure, scrollRef]);

  useLayoutEffect(() => {
    const strip = stripRef.current;
    const scroll = scrollRef.current;
    if (!strip || !scroll) return;
    const resize = new ResizeObserver(() => {
      const active = scroll.querySelector<HTMLElement>(".tab[data-active='true']");
      if (active) {
        const tab = active.getBoundingClientRect();
        const viewport = scroll.getBoundingClientRect();
        if (tab.left < viewport.left) scroll.scrollLeft += tab.left - viewport.left;
        else if (tab.right > viewport.right) scroll.scrollLeft += tab.right - viewport.right;
      }
      measure();
    });
    const observeTabs = () => {
      resize.disconnect();
      resize.observe(strip);
      // Arrow visibility changes the viewport without resizing the strip or tabs.
      Array.from(scroll.children).forEach(tab => resize.observe(tab));
      measure();
    };
    const mutations = new MutationObserver(observeTabs);
    mutations.observe(scroll, { childList: true, characterData: true, subtree: true });
    scroll.addEventListener("scroll", measure, { passive: true });
    observeTabs();
    return () => {
      resize.disconnect();
      mutations.disconnect();
      scroll.removeEventListener("scroll", measure);
    };
  }, [measure, scrollRef]);
  const page = (direction: number) => {
    const scroll = scrollRef.current;
    if (scroll) scroll.scrollBy({ left: direction * Math.max(1, scroll.clientWidth * .75), behavior: "smooth" });
  };
  return <div ref={stripRef} className="tab-strip">
    {edges.before && <div className="tab-strip__controls tab-strip__controls--before">
      <button type="button" className="tab-strip__arrow" aria-label="查看前面的标签" title="查看前面的标签" onClick={() => page(-1)}>‹</button>
    </div>}
    <div className="tab-strip__window" data-before={edges.before || undefined} data-after={edges.after || undefined}>
      {children}
    </div>
    {edges.after && <div className="tab-strip__controls tab-strip__controls--after">
      <button type="button" className="tab-strip__arrow" aria-label="查看后面的标签" title="查看后面的标签" onClick={() => page(1)}>›</button>
    </div>}
  </div>;
}
