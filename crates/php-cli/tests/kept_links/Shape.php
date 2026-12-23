<?php
interface Shape
{
    public function join(Other|Unit $o, mode $m = Mode::Fast): ?Result;
}
