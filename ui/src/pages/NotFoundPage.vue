<script setup lang="ts">
import { RouterLink } from 'vue-router';
</script>

<template>
  <div class="page">
    <h1>Page not found</h1>
    <p>This address is not a Waterline page. <RouterLink to="/">Open the start page</RouterLink>.</p>
  </div>
</template>
