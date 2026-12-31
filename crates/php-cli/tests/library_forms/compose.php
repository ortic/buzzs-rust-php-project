<?php
// Locale::composeLocale(): subtags by numbered keys.
$t = fn(array $a) => print(json_encode([Locale::composeLocale($a), intl_get_error_message()]) . "\n");
$t(['language' => 'en', 'script' => 'Latn', 'region' => 'US', 'variant0' => 'NEDIS', 'variant1' => 'x']);
$t(['language' => 'sl', 'variant14' => 'last', 'variant10' => 'ten', 'variant2' => 'two', 'variant15' => 'never', 'variant02' => 'never', 'variant' . ':' => 'never']);
$t(['language' => 'zh', 'extlang0' => 'yue', 'extlang2' => 'two', 'extlang3' => 'never', 'region' => 'HK', 'private0' => 'a', 'private11' => 'b']);
$t(['language' => 'de', 'variant' => ['one', 'two'], 'variant0' => 'never', 'private' => 'p', 'private1' => 'never', 'extlang' => ['x', 'y', 'z', 'w']]);
$t(['language' => 'de', 'private3' => 'c', 'private1' => 'b']);
$t(['language' => 'de', '0' => 'zero', 'variant1a' => 'never']);
foreach ([['language' => 'de', 'variant3' => 5], ['region' => 'US'], [], ['language' => 'de', 'private0' => []], ['grandfathered' => 'i-klingon', 'variant0' => 'x']] as $a)
    try { $t($a); } catch (Throwable $e) { echo $e::class, ': ', $e->getMessage(), "\n"; }
