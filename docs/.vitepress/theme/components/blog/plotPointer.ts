// Pointer handling shared by the perf figures' plots.
//
// Mouse / pen: every move picks (hover), click picks.
// Touch: a tap picks the nearest point; pressing and dragging sideways scrubs the
// selection. The plot is `touch-action: pan-y`, so a mostly-vertical drag is left to the
// browser and scrolls the page; we only capture the pointer once horizontal movement
// clearly dominates.

export interface PlotPointerHandlers {
  onPointerdown: (evt: PointerEvent) => void
  onPointermove: (evt: PointerEvent) => void
  onPointerup: (evt: PointerEvent) => void
  onPointercancel: (evt: PointerEvent) => void
  onClick: (evt: MouseEvent) => void
}

const SLOP = 6 // CSS px before we decide between "scrub" and "scroll"

export function plotPointer(pick: (evt: PointerEvent | MouseEvent, touch: boolean) => void): PlotPointerHandlers {
  let id = -1
  let x0 = 0
  let y0 = 0
  let scrub = false
  let gaveUp = false
  let lastTouchUp = 0

  function reset() {
    id = -1
    scrub = false
    gaveUp = false
  }

  return {
    onPointerdown(evt) {
      if (evt.pointerType !== 'touch' || !evt.isPrimary) return
      id = evt.pointerId
      x0 = evt.clientX
      y0 = evt.clientY
      scrub = false
      gaveUp = false
    },
    onPointermove(evt) {
      if (evt.pointerType !== 'touch') {
        pick(evt, false)
        return
      }
      if (evt.pointerId !== id || gaveUp) return
      if (!scrub) {
        const dx = Math.abs(evt.clientX - x0)
        const dy = Math.abs(evt.clientY - y0)
        if (dx < SLOP && dy < SLOP) return
        if (dx <= dy) {
          // Vertical intent: the browser is scrolling; stay out of the way.
          gaveUp = true
          return
        }
        scrub = true
        try {
          ;(evt.currentTarget as Element).setPointerCapture(evt.pointerId)
        } catch {
          /* pointer already gone */
        }
      }
      pick(evt, true)
    },
    onPointerup(evt) {
      if (evt.pointerType !== 'touch' || evt.pointerId !== id) return
      // A tap (no scroll, no scrub) picks right away instead of waiting for the click.
      if (!gaveUp) pick(evt, true)
      lastTouchUp = Date.now()
      reset()
    },
    onPointercancel(evt) {
      if (evt.pointerId === id) reset()
    },
    onClick(evt) {
      // Touch taps were already handled on pointerup; this covers mouse and keyboard-less
      // browsers without pointer events.
      if (Date.now() - lastTouchUp < 700) return
      pick(evt, false)
    },
  }
}
