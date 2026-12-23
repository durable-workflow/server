<script setup lang="ts">
import { ref, useId } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { ApiError } from '@/api/client';
import { sessionRefusalText } from '@/api/refusals';
import { useApp } from '@/lib/context';
import { errorText } from '@/lib/composables';

/**
 * Sign-in (parity row 63). The token is posted once to `{base}/session`,
 * which answers with an HttpOnly cookie, and the field is cleared right away.
 * The token is never written to browser storage.
 */
const { session, announce } = useApp();
const route = useRoute();
const router = useRouter();

const token = ref('');
const namespace = ref('');
const access = ref<'write' | 'read'>('write');
const busy = ref(false);
const error = ref('');
const errorId = useId();

function signInError(caught: unknown): string {
  if (caught instanceof ApiError) {
    if (caught.status === 401) return 'The Server did not accept this token. Check that you copied the whole token.';
    if (caught.status === 403 && caught.reason === 'role_not_permitted_for_ui') {
      return "This token's role cannot use Waterline. Use an operator, admin or viewer token, or a runtime credential with one of those roles.";
    }
    if (caught.status === 403 && caught.reason === 'namespace_not_permitted') {
      return 'This token cannot use that namespace. Leave the namespace empty to use its default.';
    }
    if (caught.status === 404 && caught.reason === 'namespace_not_found') {
      return 'That namespace is not registered on this Server. Check the name, or leave it empty to use the default.';
    }
    if (caught.status === 404) return 'This Server does not offer Waterline sign-in. Check that the UI is enabled on the Server.';
    if (caught.status === 415 || caught.status === 422 || caught.reason === 'https_required') return caught.message;
    const refusal = sessionRefusalText(caught);
    if (refusal !== null) return refusal;
  }
  return errorText(caught);
}

async function submit(): Promise<void> {
  if (busy.value) return;
  if (token.value.trim() === '') {
    error.value = 'Enter a Server token.';
    return;
  }
  busy.value = true;
  error.value = '';
  const presented = token.value.trim();
  token.value = '';
  try {
    await session.signIn(presented, namespace.value, access.value);
    announce('Signed in.');
    const redirect = typeof route.query.redirect === 'string' && route.query.redirect.startsWith('/') && !route.query.redirect.startsWith('//') ? route.query.redirect : '/';
    await router.replace(redirect);
  } catch (caught) {
    error.value = signInError(caught);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div class="sign-in">
    <h1>Sign in to Waterline</h1>
    <p v-if="session.state.expired" class="notice notice--warn" role="status">Your session ended. Sign in again to continue.</p>
    <p>
      Paste a Server token: an operator, admin or viewer token, or a runtime credential. The Server exchanges it for a
      session cookie. Waterline does not keep the token.
    </p>
    <form class="stack" novalidate @submit.prevent="submit">
      <div class="field">
        <label for="sign-in-token">Server token</label>
        <input
          id="sign-in-token"
          v-model="token"
          type="password"
          name="token"
          autocomplete="off"
          spellcheck="false"
          required
          :aria-invalid="error ? 'true' : undefined"
          :aria-describedby="error ? errorId : undefined"
        />
      </div>
      <div class="field">
        <label for="sign-in-namespace">Namespace <span class="muted">(optional)</span></label>
        <input id="sign-in-namespace" v-model="namespace" type="text" name="namespace" autocomplete="off" placeholder="default" />
      </div>
      <fieldset class="field">
        <legend>Access</legend>
        <label class="choice"><input v-model="access" type="radio" name="access" value="write" /> Read and write, as the token's role allows</label>
        <label class="choice"><input v-model="access" type="radio" name="access" value="read" /> Read only for this session</label>
      </fieldset>
      <p v-if="error" :id="errorId" class="notice notice--bad" role="alert">{{ error }}</p>
      <div>
        <button type="submit" class="button button--primary" :disabled="busy">{{ busy ? 'Signing in…' : 'Sign in' }}</button>
      </div>
    </form>
  </div>
</template>
