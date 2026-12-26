/**
 * Holds a gain node at zero. Whatever else sets its gain meanwhile only changes what it reads
 * back as, and what it returns to on release.
 */
export class BusMute {
  private held: { param: AudioParam; value: number } | null = null;

  hold(node: GainNode): void {
    const param = node.gain;
    if (this.held?.param === param) return;
    this.release();
    const held = { param, value: param.value };
    param.cancelScheduledValues(0);
    param.value = 0;
    const take = (value: number) => {
      held.value = value;
      return param;
    };
    const keep = () => param;
    Object.defineProperty(param, "value", { configurable: true, get: () => held.value, set: take });
    Object.assign(param, {
      setValueAtTime: take,
      linearRampToValueAtTime: take,
      exponentialRampToValueAtTime: take,
      setTargetAtTime: take,
      setValueCurveAtTime: (curve: ArrayLike<number>) => take(curve[curve.length - 1]),
      cancelScheduledValues: keep,
      cancelAndHoldAtTime: keep,
    });
    this.held = held;
  }

  release(): void {
    if (!this.held) return;
    const { param, value } = this.held;
    this.held = null;
    // Uncovers the native accessor and methods on the prototype.
    for (const key of Object.getOwnPropertyNames(param)) delete (param as any)[key];
    param.value = value;
  }
}
