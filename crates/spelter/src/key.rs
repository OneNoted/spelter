pub struct B0;
pub struct B1;
pub struct True;
pub struct False;

#[diagnostic::on_unimplemented(
    message = "`{Self}` has no declaration key",
    label = "not declared with `declare!`",
    note = "declare it with `spelter::declare!`, which gives every declaration its key"
)]
pub trait Keyed {
    type Key;
}

pub trait BitEq<Other> {
    type Out;
}
impl BitEq<B0> for B0 {
    type Out = True;
}
impl BitEq<B1> for B0 {
    type Out = False;
}
impl BitEq<B0> for B1 {
    type Out = False;
}
impl BitEq<B1> for B1 {
    type Out = True;
}

pub trait And<Other> {
    type Out;
}
impl<Other> And<Other> for True {
    type Out = Other;
}
impl<Other> And<Other> for False {
    type Out = False;
}

pub trait Or<Other> {
    type Out;
}
impl<Other> Or<Other> for True {
    type Out = True;
}
impl<Other> Or<Other> for False {
    type Out = Other;
}

pub trait KeyEq<Other> {
    type Out;
}
impl KeyEq<()> for () {
    type Out = True;
}
impl<H1, T1, H2, T2> KeyEq<(H2, T2)> for (H1, T1)
where
    H1: BitEq<H2>,
    T1: KeyEq<T2>,
    <H1 as BitEq<H2>>::Out: And<<T1 as KeyEq<T2>>::Out>,
{
    type Out = <<H1 as BitEq<H2>>::Out as And<<T1 as KeyEq<T2>>::Out>>::Out;
}

pub trait Holds<D> {
    type Out;
}
impl<D> Holds<D> for () {
    type Out = False;
}
impl<D, Head, Rest> Holds<D> for (Head, Rest)
where
    D: Keyed,
    Head: Keyed,
    Rest: Holds<D>,
    Head::Key: KeyEq<D::Key>,
    <Head::Key as KeyEq<D::Key>>::Out: Or<<Rest as Holds<D>>::Out>,
{
    type Out = <<Head::Key as KeyEq<D::Key>>::Out as Or<<Rest as Holds<D>>::Out>>::Out;
}
