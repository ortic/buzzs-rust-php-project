<?php
class Square implements Shape
{
    use Counts;
    public static array $all = ['start'];
    const SIDE = Mode::Fast;
    public function join(Base|Unit $o, Mode $m = Mode::Slow): SubResult
    {
        self::$all[] = $m->name;
        $r = new SubResult($m);
        $r->seen[] = $o instanceof Named ? $o->label() : $o::class;
        $r->seen[] = $this->count();
        return $r;
    }
}
