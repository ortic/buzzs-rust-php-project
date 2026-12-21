<?php
class D { public $n; public $a=1; public ?D $d; function __construct($n) { $this->n = $n; } function __destruct() { echo "~{$this->n}\n"; if ($this->n[0]=='!') throw new Exception("x{$this->n}"); } function me() { return $this; } }
class It implements Iterator { private $i=0; function __construct(public $n) {} function __destruct() { echo "~it{$this->n}\n"; } function current(): mixed { echo "cur\n"; return $this->i; } function key(): mixed { return 1; } function next(): void { echo "next\n"; $this->i++; } function rewind(): void { echo "rew\n"; } function valid(): bool { echo "valid\n"; return $this->i<2; } }
class Ag implements IteratorAggregate { function __construct(public $n, public $k=0) {} function __destruct() { echo "~ag{$this->n}\n"; } function getIterator(): Iterator { echo "getit\n"; return $this->k ? new ArrayIterator([1,2]) : new It($this->n); } }
class Ag2 implements IteratorAggregate { function __construct(public $n) {} function __destruct() { echo "~ag2{$this->n}\n"; } function getIterator(): Traversable { echo "getit2\n"; return new Ag($this->n, 1); } }
function mk($n) { return new D($n); }
function f() {
 foreach (new It(1) as $v) echo "b$v\n"; echo "after\n";
 foreach (new Ag(2,1) as $v) echo "b$v\n"; echo "after\n";
 foreach (new Ag2(3) as $v) { echo "b$v\n"; break; } echo "after\n";
 foreach ((new Ag(4,1))->getIterator() as $v) echo "b$v\n"; echo "after\n";
 $a = new Ag(5,1); foreach ($a as $v) { $a = null; echo "b$v\n"; } echo "after\n";
 $a = new D('6'); foreach ($a as $k => $v) { $a = null; echo "b$k\n"; } echo "after\n";
 $a = new D('7'); foreach ($a as $k => &$w) { $a = null; echo "b$k\n"; } unset($w); echo "after\n";
 $a = new ArrayObject([1,2]); foreach ($a as $k => $v) { $a = null; echo "b$k\n"; } echo "after\n";
 $a = new ArrayIterator([1,2]); foreach ($a as $k => $v) { $a = null; echo "b$k\n"; } echo "after\n";
 $g = (function() { $l = new D('g'); yield 1; yield 2; })(); foreach ($g as $k => $v) { $g = null; echo "b$k\n"; } echo "after\n";
 foreach ([1,2] as $z) { $h = new Ag('h', 1); foreach ($h as $x) { $h = 0; continue 2; } }
 echo "after\n";
 foreach (['!a','!b'] as $q) {
  try { if (mk($q)) echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = !mk($q); echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = gettype(mk($q)); echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = [1, isset(mk($q)->a)]; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = [new D('in'), mk($q)->a++]; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = [new D('in'), mk($q)->a = new D('in2')]; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = mk($q) instanceof D; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = mk($q)::class; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = array_key_exists(1, [mk($q)]); echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = is_object(mk($q)); echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { foreach (mk($q) as $v) {echo "it\n";} echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = mk($q)->a; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = mk($q)?->me()?->a ?: 5; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = mk($q) ?? 5; $x = 3; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { [$x] = [mk($q)]; $x = 3; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { ['n' => $x] = ['n'=>1,'z'=>mk($q)]; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = "a" . mk($q)->n . "b"; echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { $x = (array)mk($q); echo "body\n"; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
  try { return (function() use ($q) { try { return mk($q); } finally { throw new Exception('fin'); } })(); } catch (Exception $e) { echo $e->getMessage(), ' ', $e->getPrevious()?->getMessage(), "\n"; }
 }
}
f(); 
