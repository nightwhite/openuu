package dev.openuu.app

/**
 * Items that wait until the gate opens, then go out in the order they came. It holds back the candidates that must not go
 * out before the offer, and the ones that must not be added before the answer is applied.
 */
internal class SignalGate<T>(private val deliver: (T) -> Unit) {
    private val held = ArrayList<T>()
    private var opened = false

    fun send(item: T) {
        if (opened) deliver(item) else held.add(item)
    }

    /** Opens the gate and delivers what it holds. Opening it again does nothing. */
    fun open() {
        if (opened) return
        opened = true
        for (item in held) deliver(item)
        held.clear()
    }
}
