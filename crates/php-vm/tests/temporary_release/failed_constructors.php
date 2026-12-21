<?php
class P { private function __construct() {} function __destruct() { echo "~P\n"; } }
function i() { echo spl_object_id(new stdClass), "\n"; }
i(); try { new P; } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
class Q { function __construct() { throw new Error('q'); } function __destruct() { echo "~Q\n"; } }
try { new Q; } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
try { new P(1, 2); } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
try { new Closure; } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
try { new Generator; } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
try { new WeakReference; } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
abstract class A {} try { new A; } catch (Error $e) { echo get_class($e), "\n"; } i(); $e = null; i();
class U { public int $x = X_MISSING; } try { new U; } catch (Error $e) { echo $e->getMessage(), "\n"; } i(); $e = null; i();
