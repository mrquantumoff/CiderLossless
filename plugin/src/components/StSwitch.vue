<script setup lang="ts">
/** A toggle drawn like Cider's settings switches, using its --st-switch-* tokens. */
const props = defineProps<{ modelValue: boolean; disabled?: boolean; label?: string }>();
const emit = defineEmits<{ "update:modelValue": [value: boolean] }>();
</script>

<template>
  <button
    type="button"
    role="switch"
    class="cl-switch"
    :class="{ 'is-on': props.modelValue }"
    :aria-checked="props.modelValue"
    :aria-label="props.label"
    :disabled="props.disabled"
    @click="emit('update:modelValue', !props.modelValue)"
  >
    <span class="cl-switch__thumb" />
  </button>
</template>

<style scoped>
.cl-switch {
  --w: var(--st-switch-w, 36px);
  --h: var(--st-switch-h, 22px);
  --thumb: var(--st-switch-thumb, 16px);
  --pad: var(--st-switch-pad, 3px);
  position: relative;
  flex: 0 0 auto;
  width: var(--w);
  height: var(--h);
  padding: 0;
  border: 0;
  border-radius: calc(var(--h) / 2);
  background: var(--st-track);
  cursor: pointer;
  transition: background-color 0.18s ease;
}
.cl-switch.is-on {
  background: var(--st-accent);
}
.cl-switch:disabled {
  opacity: 0.45;
  cursor: default;
}
.cl-switch:focus-visible {
  outline: none;
  box-shadow: 0 0 0 2px color-mix(in srgb, var(--st-accent) 30%, transparent);
}
.cl-switch__thumb {
  position: absolute;
  top: var(--pad);
  left: var(--pad);
  width: var(--thumb);
  height: var(--thumb);
  border-radius: 50%;
  background: #fff;
  box-shadow: 0 1px 2px rgb(0 0 0 / 25%);
  transition: transform 0.22s cubic-bezier(0.3, 1.4, 0.5, 1);
}
.cl-switch.is-on .cl-switch__thumb {
  transform: translateX(calc(var(--w) - var(--thumb) - 2 * var(--pad)));
}
</style>
